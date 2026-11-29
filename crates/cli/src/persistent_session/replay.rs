// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded decimal input files shared by the CLI and XTRE.

use std::io;

use super::MAX_FRAMES;

/// Maximum bytes in one record, including its line ending.
pub const MAX_INPUT_LINE: u64 = 12;
/// Largest byte slice that can contain a valid authored replay plan.
pub const MAX_REPLAY_BYTES: u64 = MAX_FRAMES * MAX_INPUT_LINE;

/// Decode one newline-terminated unsigned decimal input.
pub fn parse_input_line(line: &[u8]) -> io::Result<u32> {
    line.strip_suffix(b"\n")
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
        })
}

/// Decode up to 64 decimal inputs in order, accepting LF and CRLF endings.
///
/// Empty bytes represent zero inputs. A nonempty final record must end in a
/// newline. An oversize plan or the first invalid record yields a diagnostic.
pub fn parse_plan(bytes: &[u8]) -> Result<Vec<u32>, String> {
    if bytes.len() as u64 > MAX_REPLAY_BYTES {
        return Err(format!("exceeds {MAX_REPLAY_BYTES} bytes"));
    }
    let mut inputs = Vec::new();
    for (index, record) in bytes.split_inclusive(|&byte| byte == b'\n').enumerate() {
        let line = index + 1;
        let value = parse_input_line(record).map_err(|error| format!("line {line}: {error}"))?;
        if inputs.len() as u64 == MAX_FRAMES {
            return Err(format!("line {line}: at most {MAX_FRAMES} inputs"));
        }
        inputs.push(value);
    }
    Ok(inputs)
}
