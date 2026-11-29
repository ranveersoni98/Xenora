// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read};
use std::path::Path;

use xenora::persistent_session::replay::{
    MAX_INPUT_LINE, MAX_REPLAY_BYTES, parse_input_line, parse_plan,
};

use super::wire::Request;

pub(super) fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let mut line = Vec::new();
    reader
        .take(MAX_INPUT_LINE + 1)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(Request::Stop);
    }
    parse_input_line(&line).map(Request::Input)
}

pub(super) fn read_replay(path: &Path) -> Result<Vec<u32>, String> {
    let label = path.display();
    let bytes = replay_bytes(path).map_err(|error| format!("replay file {label}: {error}"))?;
    parse_plan(&bytes).map_err(|error| format!("replay file {label}: {error}"))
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
