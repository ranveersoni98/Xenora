// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Bink container inspection, packet demux and playback cursor.
//! Public format references: https://wiki.multimedia.cx/index.php/Bink_Container
//! and FFmpeg's public libavformat/bink.c format description.
//! No decoder, guest ABI, GPU resources, host file I/O or DRM functionality.
//! Frame indices and timestamps in this module are zero-based internally.
#![allow(dead_code)]

use std::ops::{Deref, Range};

const MAX_FILE: usize = 16 * 1024 * 1024;
const MAX_FRAMES: usize = 262_144;
const MAX_TRACKS: usize = 32;
const MAX_DIM: u32 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    Truncated,
    BadMagic,
    UnsupportedRevision,
    Size,
    Dimensions,
    Rate,
    Count,
    Offset,
    Packet,
    Frame,
    Track,
    Time,
    State,
}
type Result<T> = std::result::Result<T, Error>;

fn bytes<const N: usize>(data: &[u8], pos: usize) -> Result<[u8; N]> {
    data.get(pos..pos.checked_add(N).ok_or(Error::Size)?)
        .ok_or(Error::Truncated)?
        .try_into()
        .map_err(|_| Error::Truncated)
}
fn u32_at(data: &[u8], pos: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(data, pos)?))
}
fn u16_at(data: &[u8], pos: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(data, pos)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Bink1,
    Bink2,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Track {
    pub id: u32,
    pub sample_rate: u16,
    pub flags: u16,
    pub max_decoded_bytes: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    data: Range<usize>,
    key: bool,
}
#[derive(Debug)]
pub(crate) struct Movie {
    data: Vec<u8>,
    pub family: Family,
    pub revision: u8,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub flags: u32,
    pub tracks: Vec<Track>,
    frames: Vec<Frame>,
    /// Frame indices (`u32`: frame counts are capped well below that)
    /// whose frame is a keyframe, in order, built once at parse so key
    /// lookups are binary searches instead of linear rescans of every
    /// frame descriptor on each seek / `BinkGetKeyFrame` call.
    keys: Vec<u32>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioPacket<'a> {
    pub track_id: u32,
    // The first word of a nonempty audio packet describes decoded bytes.
    pub decoded_bytes: u32,
    pub payload: &'a [u8],
}

/// Inline, allocation-free list of one frame's audio packets. A frame
/// has at most one packet per track and the container admits at most
/// [`MAX_TRACKS`] tracks, so a fixed array replaces the previous
/// per-call `Vec` allocation on every demux (once per frame in playback
/// and once per frame again when a movie is opened and validated).
/// Dereferences to the populated slice in track order, exactly like the
/// `Vec` it replaces; unused trailing slots hold a zero sentinel and
/// are never exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioPacketList<'a> {
    items: [AudioPacket<'a>; MAX_TRACKS],
    len: usize,
}

impl<'a> AudioPacketList<'a> {
    fn new() -> Self {
        Self {
            items: [AudioPacket {
                track_id: 0,
                decoded_bytes: 0,
                payload: &[],
            }; MAX_TRACKS],
            len: 0,
        }
    }

    fn push(&mut self, packet: AudioPacket<'a>) {
        // The demux loop visits each admitted track once, so `len` can
        // never reach the array bound.
        self.items[self.len] = packet;
        self.len += 1;
    }
}

impl<'a> Deref for AudioPacketList<'a> {
    type Target = [AudioPacket<'a>];

    fn deref(&self) -> &Self::Target {
        &self.items[..self.len]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Packets<'a> {
    pub audio: AudioPacketList<'a>,
    pub video: &'a [u8],
}

impl Movie {
    /// BINKHDR.Size at +4 excludes the first eight bytes. Bound the guest
    /// copy before allocating it, including when only the header is mapped.
    pub(crate) fn declared_size(header: &[u8]) -> Result<usize> {
        let size = (u32_at(header, 4)? as usize)
            .checked_add(8)
            .ok_or(Error::Size)?;
        if !(44..=MAX_FILE).contains(&size) {
            return Err(Error::Size);
        }
        Ok(size)
    }

    pub(crate) fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 44 {
            return Err(Error::Truncated);
        }
        if data.len() > MAX_FILE {
            return Err(Error::Size);
        }
        let family = match &data[..3] {
            b"BIK" => Family::Bink1,
            b"KB2" => Family::Bink2,
            _ => return Err(Error::BadMagic),
        };
        let revision = data[3];
        let extended = match (family, revision) {
            (Family::Bink1, b'b' | b'f' | b'g' | b'h' | b'i') => false,
            (Family::Bink1, b'k') => true,
            (Family::Bink2, b'a' | b'd' | b'f' | b'g' | b'h') => false,
            (Family::Bink2, b'i' | b'j' | b'k') => true,
            _ => return Err(Error::UnsupportedRevision),
        };
        let declared = Self::declared_size(data)?;
        // Standalone, exact-size files only; no embedded/executable containers.
        if declared != data.len() {
            return Err(Error::Size);
        }
        let count = u32_at(data, 8)? as usize;
        let largest = u32_at(data, 12)? as usize;
        if count == 0 || count > MAX_FRAMES || largest == 0 || largest > declared {
            return Err(Error::Count);
        }
        let width = u32_at(data, 20)?;
        let height = u32_at(data, 24)?;
        if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
            return Err(Error::Dimensions);
        }
        let fps_num = u32_at(data, 28)?;
        let fps_den = u32_at(data, 32)?;
        if fps_num == 0 || fps_den == 0 {
            return Err(Error::Rate);
        }
        let flags = u32_at(data, 36)?;
        let ntracks = u32_at(data, 40)? as usize;
        if ntracks > MAX_TRACKS {
            return Err(Error::Count);
        }
        let track_base = if extended { 48usize } else { 44usize };
        let track_end = track_base.checked_add(ntracks * 12).ok_or(Error::Size)?;
        let table_end = track_end.checked_add((count + 1) * 4).ok_or(Error::Size)?;
        if table_end > data.len() {
            return Err(Error::Truncated);
        }
        let mut tracks: Vec<Track> = Vec::with_capacity(ntracks);
        for i in 0..ntracks {
            let max_decoded_bytes = u32_at(data, track_base + i * 4)?;
            let sample_rate = u16_at(data, track_base + ntracks * 4 + i * 4)?;
            let flags = u16_at(data, track_base + ntracks * 4 + i * 4 + 2)?;
            let id = u32_at(data, track_base + ntracks * 8 + i * 4)?;
            if sample_rate == 0
                || max_decoded_bytes as usize > MAX_FILE
                || tracks.iter().any(|t| t.id == id)
            {
                return Err(Error::Track);
            }
            tracks.push(Track {
                id,
                sample_rate,
                flags,
                max_decoded_bytes,
            });
        }
        let mut frames = Vec::with_capacity(count);
        for i in 0..count {
            let raw = u32_at(data, track_end + 4 * i)?;
            let next = u32_at(data, track_end + 4 * (i + 1))?;
            let lo = (raw & !1) as usize;
            let hi = (next & !1) as usize;
            if lo < table_end || hi <= lo || hi > declared || hi - lo > largest {
                return Err(Error::Offset);
            }
            frames.push(Frame {
                data: lo..hi,
                key: raw & 1 != 0 || i == 0,
            });
        }
        if frames.last().map(|f| f.data.end) != Some(declared) {
            return Err(Error::Offset);
        }
        let keys = frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.key)
            .map(|(i, _)| i as u32)
            .collect::<Vec<u32>>();
        let movie = Self {
            data: data.to_vec(),
            family,
            revision,
            width,
            height,
            fps_num,
            fps_den,
            flags,
            tracks,
            frames,
            keys,
        };
        // Validate packet framing up front. No compressed bytes are decoded.
        for i in 0..movie.frame_count() {
            movie.packets(i)?;
        }
        Ok(movie)
    }
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.len()
    }
    pub(crate) fn keyframe(&self, frame: usize) -> Result<bool> {
        self.frames.get(frame).map(|f| f.key).ok_or(Error::Frame)
    }
    pub(crate) fn previous_key(&self, frame: usize) -> Result<usize> {
        if frame >= self.frame_count() {
            return Err(Error::Frame);
        }
        let index = self.keys.partition_point(|&k| (k as usize) <= frame);
        index
            .checked_sub(1)
            .map(|i| self.keys[i] as usize)
            .ok_or(Error::Frame)
    }
    pub(crate) fn next_key(&self, frame: usize) -> Result<Option<usize>> {
        if frame >= self.frame_count() {
            return Err(Error::Frame);
        }
        let index = self.keys.partition_point(|&k| (k as usize) < frame);
        Ok(self.keys.get(index).map(|&k| k as usize))
    }
    /// Keyframe frame indices in order (see the `keys` field).
    pub(crate) fn keyframes(&self) -> &[u32] {
        &self.keys
    }
    pub(crate) fn nearest_key(&self, frame: usize) -> Result<usize> {
        let before = self.previous_key(frame)?;
        Ok(match self.next_key(frame)? {
            Some(after) if after - frame < frame - before => after,
            _ => before,
        })
    }
    pub(crate) fn timestamp(&self, frame: usize) -> Result<u64> {
        // Allow frame_count for the exclusive end timestamp.
        if frame > self.frame_count() {
            return Err(Error::Frame);
        }
        // `frame * fps_den * 10^7 / fps_num`, in u64 when the product
        // fits (the usual small rates and frame counts) and in u128
        // otherwise; both truncate identically and overflow of the
        // final ticks value is still `Error::Time`.
        if let Some(product) = (frame as u64)
            .checked_mul(u64::from(self.fps_den))
            .and_then(|v| v.checked_mul(10_000_000))
        {
            return Ok(product / u64::from(self.fps_num));
        }
        let ticks =
            (frame as u128) * u128::from(self.fps_den) * 10_000_000 / u128::from(self.fps_num);
        u64::try_from(ticks).map_err(|_| Error::Time)
    }
    pub(crate) fn duration(&self) -> Result<u64> {
        self.timestamp(self.frame_count())
    }
    pub(crate) fn frame_at(&self, ticks: u64) -> Result<Option<usize>> {
        if ticks >= self.duration()? {
            return Ok(None);
        }
        // Binary search the rounded timestamps; handles fractional rates.
        let (mut lo, mut hi) = (0usize, self.frame_count());
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.timestamp(mid)? <= ticks {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(Some(lo))
    }
    pub(crate) fn frame_bytes(&self, frame: usize) -> Result<&[u8]> {
        let f = self.frames.get(frame).ok_or(Error::Frame)?;
        self.data.get(f.data.clone()).ok_or(Error::Offset)
    }
    pub(crate) fn packets(&self, frame: usize) -> Result<Packets<'_>> {
        let mut audio = AudioPacketList::new();
        let video = self.demux(frame, Some(&mut audio))?;
        Ok(Packets { audio, video })
    }

    /// The frame's video packet, with exactly the validation
    /// [`Movie::packets`] performs (every audio track header is still
    /// walked and bounds/decoded-size checked, in the same order, so
    /// the same malformed frames fail the same way) but without
    /// building the audio packet list. Playback paths that only copy
    /// video, or only validate a frame, use this instead of demuxing
    /// the audio list and discarding it.
    pub(crate) fn video_packet(&self, frame: usize) -> Result<&[u8]> {
        self.demux(frame, None)
    }

    fn demux<'a>(
        &'a self,
        frame: usize,
        mut audio: Option<&mut AudioPacketList<'a>>,
    ) -> Result<&'a [u8]> {
        let data = self.frame_bytes(frame)?;
        let mut pos = 0usize;
        for track in &self.tracks {
            let size = u32_at(data, pos).map_err(|_| Error::Packet)? as usize;
            pos += 4;
            let end = pos.checked_add(size).ok_or(Error::Packet)?;
            let packet = data.get(pos..end).ok_or(Error::Packet)?;
            if size != 0 {
                if size < 4 {
                    return Err(Error::Packet);
                }
                let decoded_bytes = u32_at(packet, 0)?;
                if decoded_bytes > track.max_decoded_bytes {
                    return Err(Error::Packet);
                }
                if let Some(list) = audio.as_mut() {
                    list.push(AudioPacket {
                        track_id: track.id,
                        decoded_bytes,
                        payload: &packet[4..],
                    });
                }
            }
            pos = end;
        }
        let video = data.get(pos..).ok_or(Error::Packet)?;
        if video.is_empty() {
            return Err(Error::Packet);
        }
        Ok(video)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Ready,
    Paused,
    Ended,
}
#[derive(Debug)]
pub(crate) struct Cursor {
    frame: usize,
    mode: Mode,
    looping: bool,
    generation: u64,
    anchor: u64,
    media_anchor: u64,
    paused_at: Option<u64>,
    last_clock: u64,
}
impl Cursor {
    pub(crate) fn new(now: u64) -> Self {
        Self {
            frame: 0,
            mode: Mode::Ready,
            looping: false,
            generation: 0,
            anchor: now,
            media_anchor: 0,
            paused_at: None,
            last_clock: now,
        }
    }
    pub(crate) fn position(&self) -> usize {
        self.frame
    }
    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    pub(crate) fn set_looping(&mut self, enabled: bool) {
        self.looping = enabled;
    }
    fn clock(&mut self, now: u64) -> Result<()> {
        if now < self.last_clock {
            return Err(Error::Time);
        }
        self.last_clock = now;
        Ok(())
    }
    pub(crate) fn elapsed(&self, now: u64) -> Result<u64> {
        if now < self.last_clock {
            return Err(Error::Time);
        }
        self.media_anchor
            .checked_add(
                self.paused_at
                    .unwrap_or(now)
                    .checked_sub(self.anchor)
                    .ok_or(Error::Time)?,
            )
            .ok_or(Error::Time)
    }
    pub(crate) fn pause(&mut self, now: u64) -> Result<()> {
        self.clock(now)?;
        if self.mode == Mode::Ended {
            return Err(Error::State);
        }
        if self.mode == Mode::Ready {
            self.paused_at = Some(now);
            self.mode = Mode::Paused;
        }
        Ok(())
    }
    pub(crate) fn resume(&mut self, now: u64) -> Result<()> {
        self.clock(now)?;
        if self.mode == Mode::Ended {
            return Err(Error::State);
        }
        if let Some(paused) = self.paused_at {
            self.anchor = self.anchor.checked_add(now - paused).ok_or(Error::Time)?;
            self.paused_at = None;
            self.mode = Mode::Ready;
        }
        Ok(())
    }
    pub(crate) fn seek(&mut self, movie: &Movie, frame: usize, now: u64) -> Result<usize> {
        let key = movie.previous_key(frame)?;
        let timestamp = movie.timestamp(frame)?;
        let generation = self.generation.checked_add(1).ok_or(Error::State)?;
        self.clock(now)?;
        self.frame = frame;
        self.anchor = now;
        self.media_anchor = timestamp;
        self.generation = generation;
        if self.mode == Mode::Ended {
            self.mode = Mode::Ready;
        }
        self.paused_at = if self.mode == Mode::Paused {
            Some(now)
        } else {
            None
        };
        // Caller must begin decoding at key, then decode up to frame.
        Ok(key)
    }
    pub(crate) fn due(&self, movie: &Movie, now: u64) -> Result<bool> {
        if self.mode != Mode::Ready {
            return Ok(false);
        }
        Ok(self.elapsed(now)? >= movie.timestamp(self.frame)?)
    }
    pub(crate) fn should_skip(&self, movie: &Movie, now: u64) -> Result<bool> {
        if self.mode != Mode::Ready || self.frame + 1 >= movie.frame_count() {
            return Ok(false);
        }
        // Presentation lateness only: never skips predictive decoding.
        Ok(self.elapsed(now)? >= movie.timestamp(self.frame + 1)?)
    }
    pub(crate) fn advance(&mut self, movie: &Movie, now: u64) -> Result<bool> {
        self.clock(now)?;
        if self.mode != Mode::Ready || self.frame >= movie.frame_count() {
            return Err(Error::State);
        }
        if self.frame + 1 < movie.frame_count() {
            self.frame += 1;
            return Ok(true);
        }
        if self.looping {
            self.seek(movie, 0, now)?;
            return Ok(true);
        }
        self.mode = Mode::Ended;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn put(d: &mut [u8], p: usize, v: u32) {
        d[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn fixture(extended: bool, audio: bool) -> Vec<u8> {
        let base = if extended { 48 } else { 44 };
        let tracks = if audio { 12 } else { 0 };
        let table = base + tracks;
        let start = table + 16;
        let step = if audio { 12 } else { 4 };
        let len = start + 3 * step;
        let mut d = vec![0; len];
        d[..4].copy_from_slice(if extended { b"KB2i" } else { b"KB2f" });
        put(&mut d, 4, len as u32 - 8);
        put(&mut d, 8, 3);
        put(&mut d, 12, step as u32);
        put(&mut d, 16, 3);
        put(&mut d, 20, 640);
        put(&mut d, 24, 360);
        put(&mut d, 28, 25);
        put(&mut d, 32, 1);
        if audio {
            put(&mut d, 40, 1);
            put(&mut d, base, 16);
            d[base + 4..base + 6].copy_from_slice(&8000u16.to_le_bytes());
            put(&mut d, base + 8, 7);
        }
        for i in 0..4 {
            put(
                &mut d,
                table + 4 * i,
                ((start + i * step) as u32) | u32::from(i == 0 || i == 2),
            );
        }
        for i in 0..3 {
            let p = start + i * step;
            if audio {
                put(&mut d, p, 6);
                put(&mut d, p + 4, 8);
                d[p + 8..p + 10].copy_from_slice(&[8, 9]);
                d[p + 10..p + 12].copy_from_slice(&[i as u8, 42]);
            } else {
                d[p..p + 4].copy_from_slice(&[i as u8, 42, 43, 44]);
            }
        }
        d
    }
    fn movie() -> Movie {
        Movie::parse(&fixture(false, false)).unwrap()
    }
    #[test]
    fn wave16_header() {
        let m = movie();
        assert_eq!(
            (m.family, m.width, m.height, m.frame_count()),
            (Family::Bink2, 640, 360, 3)
        );
    }
    #[test]
    fn wave16_extended_header() {
        assert_eq!(Movie::parse(&fixture(true, false)).unwrap().revision, b'i');
    }
    #[test]
    fn wave16_bink1_header() {
        let mut d = fixture(false, false);
        d[..4].copy_from_slice(b"BIKi");
        assert_eq!(Movie::parse(&d).unwrap().family, Family::Bink1);
    }
    #[test]
    fn wave16_bad_magic() {
        let mut d = fixture(false, false);
        d[0] = 0;
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::BadMagic);
    }
    #[test]
    fn wave16_unknown_revision() {
        let mut d = fixture(false, false);
        d[3] = b'z';
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::UnsupportedRevision);
    }
    #[test]
    fn wave16_truncated_header() {
        assert_eq!(Movie::parse(&[0; 43]).unwrap_err(), Error::Truncated);
    }
    #[test]
    fn wave16_declared_size() {
        let mut d = fixture(false, false);
        put(&mut d, 4, 1);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Size);
    }
    #[test]
    fn wave16_zero_count() {
        let mut d = fixture(false, false);
        put(&mut d, 8, 0);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Count);
    }
    #[test]
    fn wave16_excessive_count() {
        let mut d = fixture(false, false);
        put(&mut d, 8, u32::MAX);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Count);
    }
    #[test]
    fn wave16_invalid_dimensions() {
        let mut d = fixture(false, false);
        put(&mut d, 20, 0);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Dimensions);
    }
    #[test]
    fn wave16_invalid_rate() {
        let mut d = fixture(false, false);
        put(&mut d, 32, 0);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Rate);
    }
    #[test]
    fn wave16_track_limit() {
        let mut d = fixture(false, false);
        put(&mut d, 40, 33);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Count);
    }
    #[test]
    fn wave16_bad_first_offset() {
        let mut d = fixture(false, false);
        put(&mut d, 44, 1);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Offset);
    }
    #[test]
    fn wave16_bad_last_offset() {
        let mut d = fixture(false, false);
        put(&mut d, 56, u32::MAX);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Offset);
    }
    #[test]
    fn wave16_zero_length_frame() {
        let mut d = fixture(false, false);
        put(&mut d, 48, 60);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Offset);
    }
    #[test]
    fn wave16_packet_splitting() {
        let m = Movie::parse(&fixture(false, true)).unwrap();
        let p = m.packets(1).unwrap();
        assert_eq!(
            p.audio[0],
            AudioPacket {
                track_id: 7,
                decoded_bytes: 8,
                payload: &[8, 9]
            }
        );
        assert_eq!(p.video, &[1, 42]);
    }
    #[test]
    fn wave16_packet_overrun() {
        let mut d = fixture(false, true);
        put(&mut d, 72, 1000);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Packet);
    }
    #[test]
    fn wave16_packet_decoded_limit() {
        let mut d = fixture(false, true);
        put(&mut d, 76, 17);
        assert_eq!(Movie::parse(&d).unwrap_err(), Error::Packet);
    }
    #[test]
    fn wave16_keys() {
        let m = movie();
        assert!(m.keyframe(0).unwrap());
        assert!(!m.keyframe(1).unwrap());
        assert_eq!(m.previous_key(1).unwrap(), 0);
        assert_eq!(m.next_key(1).unwrap(), Some(2));
        assert_eq!(m.nearest_key(1).unwrap(), 0);
    }
    #[test]
    fn wave16_bad_frame() {
        let m = movie();
        assert_eq!(m.frame_bytes(3), Err(Error::Frame));
    }
    #[test]
    fn wave16_time() {
        let m = movie();
        assert_eq!(m.timestamp(1).unwrap(), 400000);
        assert_eq!(m.duration().unwrap(), 1200000);
        assert_eq!(m.frame_at(800000).unwrap(), Some(2));
        assert_eq!(m.frame_at(1200000).unwrap(), None);
    }
    #[test]
    fn wave16_pause_resume() {
        let m = movie();
        let mut c = Cursor::new(100);
        c.pause(200).unwrap();
        assert_eq!(c.elapsed(1000).unwrap(), 100);
        assert!(!c.due(&m, 1000).unwrap());
        c.resume(1000).unwrap();
        assert_eq!(c.elapsed(1100).unwrap(), 200);
    }
    #[test]
    fn wave16_seek_generation() {
        let m = movie();
        let mut c = Cursor::new(0);
        assert_eq!(c.seek(&m, 1, 50).unwrap(), 0);
        assert_eq!(c.position(), 1);
        assert_eq!(c.generation(), 1);
        assert!(c.due(&m, 50).unwrap());
    }
    #[test]
    fn wave16_eof() {
        let m = movie();
        let mut c = Cursor::new(0);
        c.seek(&m, 2, 0).unwrap();
        assert!(!c.advance(&m, 1).unwrap());
        assert_eq!(c.mode(), Mode::Ended);
        assert_eq!(c.advance(&m, 2), Err(Error::State));
    }
    #[test]
    fn wave16_loop() {
        let m = movie();
        let mut c = Cursor::new(0);
        c.set_looping(true);
        c.seek(&m, 2, 0).unwrap();
        assert!(c.advance(&m, 1).unwrap());
        assert_eq!(c.position(), 0);
        assert_eq!(c.generation(), 2);
    }
    #[test]
    fn wave16_clock_regression() {
        let mut c = Cursor::new(10);
        assert_eq!(c.pause(9), Err(Error::Time));
    }
    #[test]
    fn wave16_presentation_lateness() {
        let m = movie();
        let c = Cursor::new(0);
        assert!(!c.should_skip(&m, 399999).unwrap());
        assert!(c.should_skip(&m, 400000).unwrap());
    }
}
