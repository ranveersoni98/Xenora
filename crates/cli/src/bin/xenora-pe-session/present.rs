// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded binary live-presentation transport.
//!
//! The default supervisor output is a line protocol intended for transcripts
//! and tests. A live guest display needs the pixels themselves, so
//! `--present` selects this framing instead:
//!
//! ```text
//! magic   XPF1
//! message tag:u8 length:u32le payload
//!   R  ready,      length 0
//!   F  frame,      sequence:u64 width:u32 height:u32 presented_ns:u64
//!                  sha256:[u8;32] rgba:[u8; width*height*4]
//!   D  done,       length 8, frames:u64
//! ```
//!
//! The supervisor writes one frame only after the host has consumed the
//! previous one, so the transport itself holds at most one frame. Every
//! message length is checked before allocation and the frame dimensions stay
//! inside the session protocol's 256 by 256 limit, which bounds one message
//! to `56 + 256*256*4` bytes.
//!
//! `presented_ns` is monotonic supervisor time in nanoseconds at the moment
//! the frame was received from the worker. A consumer can use successive
//! values to measure guest frame cadence without being misled by pipe or
//! scheduling delay on its own thread.

use std::io::{self, Write};

#[cfg(test)]
use std::io::Read;

pub(super) const MAGIC: [u8; 4] = *b"XPF1";
pub(super) const MAX_DIMENSION: u32 = 256;
/// Fixed frame header: sequence, width, height, timestamp and SHA-256.
const FRAME_HEADER: usize = 8 + 4 + 4 + 8 + 32;
/// Hard ceiling for one message, including a largest permitted frame.
pub(super) const MAX_MESSAGE_BYTES: usize =
    FRAME_HEADER + (MAX_DIMENSION as usize) * (MAX_DIMENSION as usize) * 4;

const TAG_READY: u8 = b'R';
const TAG_FRAME: u8 = b'F';
const TAG_DONE: u8 = b'D';

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Message {
    Ready,
    Frame {
        sequence: u64,
        width: u32,
        height: u32,
        presented_ns: u64,
        sha256: [u8; 32],
        rgba: Vec<u8>,
    },
    Done {
        frames: u64,
    },
}

pub(super) fn write_magic(mut writer: impl Write) -> io::Result<()> {
    writer.write_all(&MAGIC)?;
    writer.flush()
}

pub(super) fn write_message(mut writer: impl Write, message: &Message) -> io::Result<()> {
    match message {
        Message::Ready => write_framed(&mut writer, TAG_READY, &[]),
        Message::Frame {
            sequence,
            width,
            height,
            presented_ns,
            sha256,
            rgba,
        } => {
            let expected = frame_len(*width, *height)?;
            if rgba.len() != expected {
                return Err(invalid(
                    "frame RGBA byte count does not match its dimensions",
                ));
            }
            let mut header = [0; FRAME_HEADER];
            header[0..8].copy_from_slice(&sequence.to_le_bytes());
            header[8..12].copy_from_slice(&width.to_le_bytes());
            header[12..16].copy_from_slice(&height.to_le_bytes());
            header[16..24].copy_from_slice(&presented_ns.to_le_bytes());
            header[24..].copy_from_slice(sha256);
            write_framed(&mut writer, TAG_FRAME, &[&header, rgba])
        }
        Message::Done { frames } => write_framed(&mut writer, TAG_DONE, &[&frames.to_le_bytes()]),
    }
}

/// Read one message. `Ok(None)` means the stream ended between messages.
#[cfg(test)]
pub(super) fn read_message(mut reader: impl Read) -> io::Result<Option<Message>> {
    let Some(tag) = read_tag(&mut reader)? else {
        return Ok(None);
    };
    let length = read_u32(&mut reader)? as usize;
    if length > MAX_MESSAGE_BYTES {
        return Err(invalid("presentation message exceeds the bounded size"));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    let message = match tag {
        TAG_READY if payload.is_empty() => Message::Ready,
        TAG_READY => return Err(invalid("ready message has a payload")),
        TAG_DONE if payload.len() == 8 => Message::Done {
            frames: u64::from_le_bytes(payload[..8].try_into().expect("eight bytes")),
        },
        TAG_DONE => return Err(invalid("done message has the wrong length")),
        TAG_FRAME => parse_frame(&payload)?,
        _ => return Err(invalid("unknown presentation message tag")),
    };
    Ok(Some(message))
}

#[cfg(test)]
fn parse_frame(payload: &[u8]) -> io::Result<Message> {
    if payload.len() < FRAME_HEADER {
        return Err(invalid("frame message is shorter than its header"));
    }
    let sequence = u64::from_le_bytes(payload[0..8].try_into().expect("eight bytes"));
    let width = u32::from_le_bytes(payload[8..12].try_into().expect("four bytes"));
    let height = u32::from_le_bytes(payload[12..16].try_into().expect("four bytes"));
    let presented_ns = u64::from_le_bytes(payload[16..24].try_into().expect("eight bytes"));
    let mut sha256 = [0; 32];
    sha256.copy_from_slice(&payload[24..FRAME_HEADER]);
    let expected = frame_len(width, height)?;
    let rgba = payload[FRAME_HEADER..].to_vec();
    if rgba.len() != expected {
        return Err(invalid("frame message has the wrong RGBA byte count"));
    }
    Ok(Message::Frame {
        sequence,
        width,
        height,
        presented_ns,
        sha256,
        rgba,
    })
}

pub(super) fn frame_len(width: u32, height: u32) -> io::Result<usize> {
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
        return Err(invalid("frame dimensions must be between 1 and 256"));
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| invalid("frame byte count overflows"))
}

fn write_framed(writer: &mut impl Write, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    if length > MAX_MESSAGE_BYTES {
        return Err(invalid("presentation message exceeds the bounded size"));
    }
    writer.write_all(&[tag])?;
    writer.write_all(&(length as u32).to_le_bytes())?;
    for part in parts {
        writer.write_all(part)?;
    }
    writer.flush()
}

#[cfg(test)]
fn read_tag(mut reader: impl Read) -> io::Result<Option<u8>> {
    let mut tag = [0];
    match reader.read_exact(&mut tag) {
        Ok(()) => Ok(Some(tag[0])),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn read_u32(mut reader: impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::{
        MAGIC, MAX_MESSAGE_BYTES, Message, frame_len, read_message, write_magic, write_message,
    };

    fn encoded(message: &Message) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_magic(&mut bytes).unwrap();
        write_message(&mut bytes, message).unwrap();
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Message> {
        assert!(bytes.starts_with(&MAGIC));
        read_message(&bytes[MAGIC.len()..]).unwrap()
    }

    fn frame(sequence: u64, width: u32, height: u32, presented_ns: u64) -> Message {
        let rgba = (0..frame_len(width, height).unwrap())
            .map(|index| (index % 251) as u8)
            .collect();
        Message::Frame {
            sequence,
            width,
            height,
            presented_ns,
            sha256: [0x5a; 32],
            rgba,
        }
    }

    #[test]
    fn all_messages_round_trip_through_the_bounded_framing() {
        for message in [
            Message::Ready,
            Message::Done { frames: 7 },
            frame(1, 4, 3, 0),
            frame(2, 64, 64, 16_666_667),
        ] {
            assert_eq!(decode(&encoded(&message)), Some(message));
        }
    }

    #[test]
    fn successive_frames_may_change_resolution_and_keep_one_stream() {
        let mut bytes = Vec::new();
        write_magic(&mut bytes).unwrap();
        let first = frame(1, 4, 3, 0);
        let second = frame(2, 8, 5, 16_000_000);
        let third = frame(3, 64, 64, 33_000_000);
        write_message(&mut bytes, &first).unwrap();
        write_message(&mut bytes, &second).unwrap();
        write_message(&mut bytes, &third).unwrap();
        let mut stream = &bytes[MAGIC.len()..];
        assert_eq!(read_message(&mut stream).unwrap(), Some(first));
        assert_eq!(read_message(&mut stream).unwrap(), Some(second));
        assert_eq!(read_message(&mut stream).unwrap(), Some(third));
        assert_eq!(read_message(&mut stream).unwrap(), None);
    }

    #[test]
    fn stream_ends_cleanly_only_between_messages() {
        let bytes = encoded(&Message::Ready);
        let mut stream = &bytes[MAGIC.len()..];
        assert_eq!(read_message(&mut stream).unwrap(), Some(Message::Ready));
        assert_eq!(read_message(&mut stream).unwrap(), None);

        let bytes = encoded(&frame(1, 4, 3, 0));
        let truncated = &bytes[..bytes.len() - 1];
        let error = read_message(&truncated[MAGIC.len()..]).unwrap_err();
        assert!(
            error.to_string().contains("failed to fill whole buffer"),
            "{error}"
        );
    }

    #[test]
    fn mismatched_lengths_and_dimensions_are_refused_before_use() {
        let mut bytes = Vec::new();
        write_magic(&mut bytes).unwrap();
        write_message(&mut bytes, &frame(1, 4, 3, 0)).unwrap();
        // Corrupt the width in the payload to a different valid size.
        let payload_start = MAGIC.len() + 1 + 4;
        bytes[payload_start + 8..payload_start + 12].copy_from_slice(&8u32.to_le_bytes());
        let error = read_message(&bytes[MAGIC.len()..]).unwrap_err();
        assert!(error.to_string().contains("RGBA byte count"), "{error}");

        let oversized = [b'F', 0xff, 0xff, 0xff, 0x7f];
        let error = read_message(&oversized[..]).unwrap_err();
        assert!(error.to_string().contains("bounded size"), "{error}");

        let mut wrong = Vec::new();
        write_magic(&mut wrong).unwrap();
        wrong.extend_from_slice(&[b'R', 1, 0, 0, 0, 0]);
        let error = read_message(&wrong[MAGIC.len()..]).unwrap_err();
        assert!(error.to_string().contains("payload"), "{error}");

        assert!(frame_len(0, 3).is_err());
        assert!(frame_len(257, 3).is_err());
        assert!(MAX_MESSAGE_BYTES >= frame_len(256, 256).unwrap());
    }

    #[test]
    fn writes_the_original_pixels_through_short_writes() {
        struct ShortWriter<'a> {
            rgba: &'a [u8],
            bytes: Vec<u8>,
            flushes: usize,
        }

        impl Write for ShortWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                const RGBA_START: usize = 1 + 4 + 56;
                if let Some(offset) = self.bytes.len().checked_sub(RGBA_START) {
                    assert!(std::ptr::eq(bytes, &self.rgba[offset..]));
                }
                let count = bytes.len().min(7);
                self.bytes.extend_from_slice(&bytes[..count]);
                Ok(count)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let message = frame(17, 4, 3, 900);
        let Message::Frame { rgba, .. } = &message else {
            unreachable!();
        };
        let mut writer = ShortWriter {
            rgba,
            bytes: Vec::new(),
            flushes: 0,
        };
        write_message(&mut writer, &message).unwrap();
        assert_eq!(&writer.bytes[..5], &[b'F', 104, 0, 0, 0]);
        assert_eq!(writer.flushes, 1);
        assert_eq!(
            read_message(writer.bytes.as_slice()).unwrap(),
            Some(message)
        );
    }

    #[test]
    fn write_refuses_a_frame_whose_bytes_do_not_match_its_dimensions() {
        let message = Message::Frame {
            sequence: 1,
            width: 4,
            height: 3,
            presented_ns: 0,
            sha256: [0; 32],
            rgba: vec![0; 3],
        };
        let mut bytes = Vec::new();
        let error = write_message(&mut bytes, &message).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("RGBA byte count"), "{error}");
        assert!(bytes.is_empty());
    }
}
