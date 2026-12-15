// SPDX-License-Identifier: GPL-3.0-or-later
//! Bink metadata services and packet fixtures. No compressed frame is decoded.
use super::ServicesState;
use super::bink_container::{Cursor, Mode, Movie};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "xenora_bink_fixture.dll";
const INVALID: u64 = 0x80070057;
const BUSY: u64 = 0x800700aa;
const SMALL: u64 = 0x8007007a;
const EMPTY: u64 = 0x80070103;
const OOM: u64 = 0x8007000e;
const NOT_IMPL: u64 = 0x80004001;
const MAX_FILE: usize = 16 * 1024 * 1024;
const MAX_TOTAL: usize = 32 * 1024 * 1024;
const MAX_MOVIES: usize = 8;
const MAX_WORKERS: usize = 16;
type R<T> = Result<T, u64>;

fn check(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || n == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
fn n(v: u64, max: usize) -> R<usize> {
    let v = usize::try_from(v).map_err(|_| INVALID)?;
    if v == 0 || v > max {
        Err(INVALID)
    } else {
        Ok(v)
    }
}
fn put(m: &mut GuestMemory, p: u64, v: u64) -> R<()> {
    // No separate pre-validation: `write_u64` resolves the whole span
    // before copying any byte, so an invalid pointer fails with the
    // same INVALID and writes nothing, without a second resolver walk.
    // The null-pointer rejection `check` applied is kept explicitly.
    if p == 0 {
        return Err(INVALID);
    }
    m.write_u64(p, v).map_err(|_| INVALID)
}
fn out(m: &mut GuestMemory, p: u64, v: &[u64]) -> R<()> {
    // Serialize into a stack buffer instead of a fresh `Vec` per call:
    // every out-record here is at most eight qwords. Larger slices keep
    // the previous heap path. As in `put`, the write itself validates
    // the whole span before copying, and the null/empty rejections
    // `check` applied are preserved.
    if p == 0 || v.is_empty() {
        return Err(INVALID);
    }
    if v.len() <= 8 {
        let mut b = [0u8; 64];
        for (i, x) in v.iter().enumerate() {
            b[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes());
        }
        return m.write_bytes(p, &b[..v.len() * 8]).map_err(|_| INVALID);
    }
    let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    m.write_bytes(p, &b).map_err(|_| INVALID)
}
fn read(m: &GuestMemory, p: u64, len: usize) -> R<Vec<u8>> {
    if p == 0 || len == 0 || p.checked_add(len as u64).is_none() {
        return Err(INVALID);
    }
    // `read_bytes` validates before copying into the local buffer, so
    // the separate pre-validation only repeated that walk.
    let mut b = vec![0; len];
    m.read_bytes(p, &mut b).map_err(|_| INVALID)?;
    Ok(b)
}
fn copy(m: &mut GuestMemory, p: u64, cap: u64, b: &[u8]) -> R<()> {
    if cap < b.len() as u64 {
        return Err(SMALL);
    };
    if b.is_empty() {
        return Ok(());
    };
    if p == 0 {
        return Err(INVALID);
    }
    // The write validates the destination span whole before copying.
    m.write_bytes(p, b).map_err(|_| INVALID)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Job {
    worker: u32,
    generation: u64,
    frame: usize,
    // Fixture-only completion instant (performance_count ticks): one frame
    // interval after submission. No host worker runs; a wait materialises
    // the completion only once `now` reaches this instant (or on an
    // INFINITE wait). This is a modelling choice for the fallback fixture,
    // not a measured Bink2Scarlett decode time.
    due: u64,
}
struct Playback {
    movie: Movie,
    cursor: Cursor,
    bytes: usize,
    packet: Option<(u64, usize)>,
    job: Option<Job>,
    buffer: Option<(u64, usize)>,
    volumes: BTreeMap<u32, u32>,
    wave47_buffer: Option<Wave47Buffer>,
    registered_planes: Vec<[Option<Wave47Buffer>; 5]>,
    /// Reusable staging for external RGBA copies: sized once on first
    /// use and kept at capacity, so a per-frame copy no longer
    /// allocates (and zero-fills) a fresh full-frame buffer each call.
    rgba_scratch: Vec<u8>,
    hbink: Option<u64>,
    open_flags: u32,
    last_frame: u32,
    sound_negotiations: Vec<Wave48SoundNegotiation>,
}
impl Playback {
    fn idle(&self) -> R<()> {
        if self.job.is_some() {
            Err(BUSY)
        } else {
            Ok(())
        }
    }
    fn stamp(&self) -> (u64, usize) {
        (self.cursor.generation(), self.cursor.position())
    }
    fn inspect(&mut self) -> R<()> {
        if self.cursor.mode() == Mode::Ended {
            return Err(EMPTY);
        }
        // Validation only: the demux still walks every audio header,
        // but no audio packet list is built to be thrown away.
        self.movie
            .video_packet(self.cursor.position())
            .map_err(|_| INVALID)?;
        self.packet = Some(self.stamp());
        self.last_frame = self.cursor.position() as u32 + 1;
        Ok(())
    }
    fn ready(&self) -> R<()> {
        if self.packet == Some(self.stamp()) {
            Ok(())
        } else {
            Err(EMPTY)
        }
    }
    fn advance(&mut self, now: u64) -> R<bool> {
        self.idle()?;
        self.ready()?;
        let advanced = self.cursor.advance(&self.movie, now).map_err(|_| INVALID)?;
        self.packet = None;
        Ok(advanced)
    }
    fn seek(&mut self, frame: usize, now: u64) -> R<usize> {
        self.idle()?;
        let k = self
            .cursor
            .seek(&self.movie, frame, now)
            .map_err(|_| INVALID)?;
        self.packet = None;
        Ok(k)
    }
}
#[derive(Default)]
struct State {
    next: u64,
    total: usize,
    movies: BTreeMap<u64, Playback>,
    workers: BTreeMap<u32, bool>,
    os_file_callbacks: Option<u64>,
    platform_query: Option<(i32, u64)>,
    wave47_file: Option<(u64, u64)>,
    wave47_sound: Option<(u64, u64)>,
    wave47_busy: bool,
    wave48_sound: Option<Wave48SoundRegistration>,
}
impl State {
    fn open(&mut self, b: &[u8], now: u64) -> R<u64> {
        let next = self.next.checked_add(1).ok_or(OOM)?;
        let handle = 0x4249_0000_0000u64.checked_add(next).ok_or(OOM)?;
        self.open_at(b, now, handle, 0, false)?;
        self.next = next;
        Ok(handle)
    }
    fn open_at(&mut self, b: &[u8], now: u64, handle: u64, flags: u32, native: bool) -> R<u64> {
        if handle == 0 || self.movies.contains_key(&handle) {
            return Err(INVALID);
        }
        if self.movies.len() >= MAX_MOVIES
            || self.total.checked_add(b.len()).ok_or(OOM)? > MAX_TOTAL
        {
            return Err(OOM);
        }
        let movie = Movie::parse(b).map_err(|_| INVALID)?;
        let sound_negotiations = wave48_sound_negotiations(&movie);
        let mut cursor = Cursor::new(now);
        cursor.set_looping(flags & W48_WILL_LOOP != 0);
        self.movies.insert(
            handle,
            Playback {
                movie,
                cursor,
                bytes: b.len(),
                packet: None,
                job: None,
                buffer: None,
                volumes: BTreeMap::new(),
                wave47_buffer: None,
                registered_planes: Vec::new(),
                rgba_scratch: Vec::new(),
                hbink: if native { Some(handle) } else { None },
                open_flags: flags,
                last_frame: 0,
                sound_negotiations,
            },
        );
        self.total += b.len();
        Ok(handle)
    }
    fn get(&mut self, h: u64) -> R<&mut Playback> {
        self.movies.get_mut(&h).ok_or(INVALID)
    }
    fn close(&mut self, h: u64) -> R<()> {
        self.get(h)?.idle()?;
        let p = self.movies.remove(&h).ok_or(INVALID)?;
        self.total -= p.bytes;
        Ok(())
    }
    fn start(&mut self, id: u32) -> R<()> {
        if self.workers.contains_key(&id) {
            return Err(BUSY);
        };
        if self.workers.len() >= MAX_WORKERS {
            return Err(OOM);
        };
        self.workers.insert(id, true);
        Ok(())
    }
    fn stop(&mut self, ids: &[u32]) -> R<()> {
        if ids.iter().any(|id| !self.workers.contains_key(id)) {
            return Err(INVALID);
        };
        for id in ids {
            self.workers.insert(*id, false);
        }
        Ok(())
    }
    fn join(&mut self, ids: &[u32]) -> R<()> {
        if ids.iter().any(|id| self.workers.get(id) != Some(&false)) {
            return Err(BUSY);
        };
        if self
            .movies
            .values()
            .any(|p| p.job.is_some_and(|j| ids.contains(&j.worker)))
        {
            return Err(BUSY);
        };
        for id in ids {
            self.workers.remove(id);
        }
        Ok(())
    }
    /// Native async submissions (`BinkDoFrameAsync{,Multi}`) name thread
    /// ids the guest started through `BinkStartAsyncThread`. That
    /// lifecycle lives in `bink_workers::Pool` (parked host threads),
    /// registered independently of this playback state with no shared
    /// handle (`services_parts/registration.rs` calls the two `register`
    /// functions separately), so this map never sees a native start --
    /// only the synthetic `StartWorker` surface populates it, which a
    /// real guest never calls. Without adoption every native async
    /// decode in a fallback run failed the strict `submit` check below
    /// and collapsed to a not-started `0`. Adopting here mirrors the
    /// guest-visible contract: an unknown id counts as started (subject
    /// to the same `MAX_WORKERS` cap), an id the synthetic surface
    /// explicitly stop-requested stays refused, and `submit`'s
    /// busy-collision rule still applies. The synthetic
    /// `SubmitPacketJob` path keeps the strict check.
    fn adopt_native_workers(&mut self, ids: &[u32]) -> R<()> {
        if ids.iter().any(|id| self.workers.get(id) == Some(&false)) {
            return Err(INVALID);
        }
        let fresh = ids
            .iter()
            .filter(|id| !self.workers.contains_key(id))
            .count();
        if self.workers.len() + fresh > MAX_WORKERS {
            return Err(OOM);
        }
        for id in ids {
            self.workers.entry(*id).or_insert(true);
        }
        Ok(())
    }
    fn submit(&mut self, h: u64, ids: &[u32], now: u64) -> R<()> {
        if ids.iter().any(|id| self.workers.get(id) != Some(&true)) {
            return Err(INVALID);
        };
        let worker = *ids
            .iter()
            .find(|id| {
                !self
                    .movies
                    .values()
                    .any(|p| p.job.is_some_and(|j| j.worker == **id))
            })
            .ok_or(BUSY)?;
        let p = self.get(h)?;
        p.idle()?;
        if p.cursor.mode() != Mode::Ready {
            return Err(BUSY);
        };
        p.packet = None;
        let (generation, frame) = p.stamp();
        let due = wave46_job_due(&p.movie, now);
        p.job = Some(Job {
            worker,
            generation,
            frame,
            due,
        });
        Ok(())
    }
    fn wait_job(&mut self, h: u64) -> R<()> {
        let p = self.get(h)?;
        let j = p.job.ok_or(EMPTY)?;
        if (j.generation, j.frame) != p.stamp() {
            return Err(INVALID);
        };
        p.inspect()?;
        p.job = None;
        Ok(())
    }
}
fn ids(m: &GuestMemory, p: u64, count: u64) -> R<Vec<u32>> {
    let count = n(count, MAX_WORKERS)?;
    // At most MAX_WORKERS ids: read them into a stack buffer in one
    // validated span instead of allocating a buffer (and, for the
    // duplicate check, a `BTreeSet`) on every submit/stop/join call.
    // The bounds/null/overflow rejection is the one `read` applied.
    if p == 0 || p.checked_add((count * 4) as u64).is_none() {
        return Err(INVALID);
    }
    let mut b = [0u8; MAX_WORKERS * 4];
    m.read_bytes(p, &mut b[..count * 4]).map_err(|_| INVALID)?;
    let mut values = Vec::with_capacity(count);
    for chunk in b[..count * 4].as_chunks::<4>().0 {
        let value = u32::from_le_bytes(*chunk);
        if values.contains(&value) {
            return Err(INVALID);
        }
        values.push(value);
    }
    Ok(values)
}

// Bink container audio-track flags (FFmpeg libavformat/bink.c
// BinkAudFlags; MultimediaWiki "Bink Container"): bit 13 set means the
// track is stereo, bit 12 selects the DCT audio algorithm over FFT.
const BINK_AUD_STEREO: u16 = 0x2000;

/// Channels of a parsed Bink audio track: stereo only when the
/// container stereo flag is set, otherwise mono.
fn bink_audio_channels(flags: u16) -> u64 {
    if flags & BINK_AUD_STEREO != 0 { 2 } else { 1 }
}

/// Buffer/format negotiation for one audio track of an opened movie:
/// `[track_id, sample_rate_hz, channels, max_decoded_bytes, track_flags]`.
/// `max_decoded_bytes` is the container-declared ceiling a caller sizes
/// its decoded-packet buffer to; `track_flags` is returned raw so the
/// caller can tell the DCT (bit 12) algorithm from FFT. Available before
/// any frame is inspected, unlike `AudioPacketInfo`, which needs a ready
/// packet. No samples are decoded here and none reach a host output
/// through this call.
fn audio_track_info(p: &Playback, track_id: u64) -> R<[u64; 5]> {
    let track = p
        .movie
        .tracks
        .iter()
        .find(|t| u64::from(t.id) == track_id)
        .ok_or(EMPTY)?;
    Ok([
        u64::from(track.id),
        u64::from(track.sample_rate),
        bink_audio_channels(track.flags),
        u64::from(track.max_decoded_bytes),
        u64::from(track.flags),
    ])
}

/// One audio track's negotiated format, recorded when a movie is opened so
/// a future Bink audio decoder has the exact sink parameters to open with.
/// Derived identically to `audio_track_info`; no samples are decoded here
/// and nothing is submitted to a host output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wave48SoundNegotiation {
    track_id: u32,
    sample_rate_hz: u64,
    channels: u64,
    max_decoded_bytes: u64,
    flags: u64,
}
fn wave48_sound_negotiations(movie: &Movie) -> Vec<Wave48SoundNegotiation> {
    movie
        .tracks
        .iter()
        .map(|t| Wave48SoundNegotiation {
            track_id: t.id,
            sample_rate_hz: u64::from(t.sample_rate),
            channels: bink_audio_channels(t.flags),
            max_decoded_bytes: u64::from(t.max_decoded_bytes),
            flags: u64::from(t.flags),
        })
        .collect()
}

// BinkSetSoundSystem evidence, checked against the sources available here:
// larp's bink.rs contains no sound-system struct (it leaves sound to the
// guest DLL and evidences only the HBINK prefix used by wave48), and no
// Xenora code read a sound-system struct before this slice; the prior
// handler read one qword at rcx and labelled it a callbacks struct.
// Public Bink headers typedef
// `BinkSetSoundSystem(BINKSNDSYSOPEN, param)` returning with
// `BINKSNDSYSOPEN(param) -> BINKSNDOPEN` and
// `BINKSNDOPEN(BINKSND*, freq, bits, chans, flags, HBINK)`, but BINKSND
// field offsets differ between header versions (MixBins/MixBinVols were
// added), and the Bink2Scarlett layout is not established in the sources
// checked; a Scarlett disassembly note records the guest passing its own
// open function with argument 0, consistent with the (fn, param) shape
// but with no BINKSND offsets. The observed (rcx, rdx) pair is therefore
// stored and classified only by whether rcx is executable guest code.
// Guest sound-open is not invoked: calling BINKSNDOPEN needs an evidenced
// BINKSND buffer, and harvesting Ready/Lock/Unlock plus routing PCM to
// GuestAudioOutput needs a decoder that does not exist yet. No silence is
// fabricated in place of decoded audio.
//
// Contract update from the ReVIctory oracle
// (`crates/victory-hle/src/bink/sound.rs`, title-derived; not Xbox
// hardware evidence): there, only logging wraps `BinkSetSoundSystem` —
// the wrapper forwards the title's own `(open, param)` to the DLL, and a
// null open is forwarded unchanged rather than treated as fatal. The
// title's sound-open takes `(snd, frequency, channels, flags, movie,
// extra)` and fills a 0x1c0-byte sound structure whose evidenced fields
// are frequency at 0x34, channels at 0x38, Lock at 0x178, Unlock at
// 0x180, OnOff at 0x1a0 and Close at 0x1a8; decoded 16-bit interleaved
// samples then flow through those callbacks into the title mixer's ring.
// Xenora has no Bink audio decoder to drive that path, so it still does
// not invoke sound-open; but the registration itself must mirror the
// oracle's pass-through shape: rcx is a function pointer, never a data
// struct to harvest, and a null rcx clears the registration instead of
// trapping. The offsets above are recorded here for the future decoder
// that would call Lock/Unlock/OnOff/Close in that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wave48SoundRegistration {
    first_arg: u64,
    second_arg: u64,
    first_arg_is_code: bool,
    leading_qwords: [u64; 4],
    leading_qwords_read: usize,
}
/// Records a real-guest `BinkSetSoundSystem(open, param)` pair verbatim.
///
/// `open` is a guest function pointer (`BINKSNDSYSOPEN`), not a data
/// struct: per the ReVIctory oracle it is stored and forwarded, never
/// dereferenced as data, and a null open (system cleared) is a valid
/// registration state, not an error. The leading-qword peek below is a
/// best-effort diagnostic for the log line only — for a code-shaped
/// `open` those qwords are instruction bytes, and a failed peek (null,
/// unmapped, or straddling an unmapped page) must not fail the
/// registration. This function therefore never errors.
fn wave48_parse_sound_registration(
    m: &GuestMemory,
    first: u64,
    second: u64,
) -> Wave48SoundRegistration {
    let mut leading_qwords = [0u64; 4];
    let mut leading_qwords_read = 0usize;
    if first != 0 {
        for (i, slot) in leading_qwords.iter_mut().enumerate() {
            let Some(addr) = first.checked_add(i as u64 * 8) else {
                break;
            };
            match m.read_u64(addr) {
                Ok(v) => {
                    *slot = v;
                    leading_qwords_read += 1;
                }
                Err(_) => break,
            }
        }
    }
    Wave48SoundRegistration {
        first_arg: first,
        second_arg: second,
        first_arg_is_code: first != 0 && m.fetch_instruction_byte(first).is_ok(),
        leading_qwords,
        leading_qwords_read,
    }
}
fn wave48_log_sound_negotiations(s: &State, handle: u64) {
    let Some(p) = s.movies.get(&handle) else {
        return;
    };
    let registered = s.wave48_sound.is_some();
    for n in &p.sound_negotiations {
        eprintln!(
            "[bink] BinkOpen audio track_id={} rate={}Hz channels={} max_decoded_bytes={} flags={:#x} sound_system_registered={registered} sound-open not invoked (BINKSND layout unverified for Bink2Scarlett; no Bink audio decoder, no PCM submitted)",
            n.track_id, n.sample_rate_hz, n.channels, n.max_decoded_bytes, n.flags,
        );
    }
}

// All functions return fixture HRESULTs and use explicit out-pointers.
// These names/signatures are not aliases of Bink2Scarlett exports.
fn dispatch(name: &str, s: &mut State, a: &Win64Args, m: &mut GuestMemory, now: u64) -> R<()> {
    match name {
        "OpenMemory" => {
            check(m, a.r8, 8, "write")?;
            let b = read(m, a.rcx, n(a.rdx, MAX_FILE)?)?;
            let h = s.open(&b, now)?;
            put(m, a.r8, h)
        }
        "Close" => {
            let hbink = s.movies.get(&a.rcx).and_then(|p| p.hbink);
            let result = s.close(a.rcx);
            if result.is_ok()
                && let Some(addr) = hbink
            {
                m.release_heap_allocation(PROCESS_HEAP, addr);
            }
            result
        }
        "FreeGlobals" => {
            if !s.movies.is_empty() || !s.workers.is_empty() || s.wave47_busy {
                Err(BUSY)
            } else {
                s.os_file_callbacks = None;
                s.platform_query = None;
                s.wave47_file = None;
                s.wave47_sound = None;
                s.wave48_sound = None;
                Ok(())
            }
        }
        "PlatformInfo" => out(
            m,
            a.rcx,
            &[1, MAX_FILE as u64, MAX_MOVIES as u64, MAX_WORKERS as u64, 0],
        ),
        "MovieInfo" => {
            let p = s.get(a.rcx)?;
            out(
                m,
                a.rdx,
                &[
                    p.movie.width as u64,
                    p.movie.height as u64,
                    p.movie.frame_count() as u64,
                    p.movie.fps_num as u64,
                    p.movie.fps_den as u64,
                    p.cursor.position() as u64,
                    p.movie.tracks.len() as u64,
                    u64::from(p.cursor.mode() == Mode::Ended),
                ],
            )
        }
        "InspectFrame" => {
            let p = s.get(a.rcx)?;
            p.idle()?;
            p.inspect()
        }
        "NextFrame" => {
            check(m, a.rdx, 8, "write")?;
            let p = s.get(a.rcx)?;
            let advanced = p.advance(now)?;
            put(m, a.rdx, u64::from(advanced))
        }
        "Goto" => {
            check(m, a.r8, 8, "write")?;
            let p = s.get(a.rcx)?;
            let key = p.seek(usize::try_from(a.rdx).map_err(|_| INVALID)?, now)?;
            put(m, a.r8, key as u64)
        }
        "GetKeyFrame" => {
            let p = s.get(a.rcx)?;
            let frame = usize::try_from(a.rdx).map_err(|_| INVALID)?;
            let k = match a.r8 {
                0 => p.movie.previous_key(frame),
                1 => p
                    .movie
                    .next_key(frame)
                    .and_then(|k| k.ok_or(super::bink_container::Error::Frame)),
                2 => p.movie.nearest_key(frame),
                _ => return Err(INVALID),
            }
            .map_err(|_| INVALID)?;
            put(m, a.r9, k as u64)
        }
        "Pause" => {
            let p = s.get(a.rcx)?;
            p.idle()?;
            match a.rdx {
                0 => p.cursor.resume(now),
                1 => p.cursor.pause(now),
                _ => return Err(INVALID),
            }
            .map_err(|_| INVALID)
        }
        "SetWillLoop" => {
            let p = s.get(a.rcx)?;
            if a.rdx > 1 {
                return Err(INVALID);
            };
            p.cursor.set_looping(a.rdx != 0);
            p.open_flags =
                (p.open_flags & !W48_WILL_LOOP) | if a.rdx != 0 { W48_WILL_LOOP } else { 0 };
            Ok(())
        }
        "Wait" | "ShouldSkip" => {
            let p = s.get(a.rcx)?;
            // BINKNOSKIP on the open: never advise skipping, whatever the
            // presentation lateness.
            let value = if name == "Wait" {
                p.cursor.due(&p.movie, now).map(|v| !v)
            } else if p.open_flags & W48_NO_SKIP != 0 {
                Ok(false)
            } else {
                p.cursor.should_skip(&p.movie, now)
            }
            .map_err(|_| INVALID)?;
            put(m, a.rdx, u64::from(value))
        }
        "PacketInfo" => {
            let p = s.get(a.rcx)?;
            p.ready()?;
            let frame = p.movie.packets(p.cursor.position()).map_err(|_| INVALID)?;
            out(
                m,
                a.rdx,
                &[
                    frame.video.len() as u64,
                    frame.audio.len() as u64,
                    p.cursor.generation(),
                ],
            )
        }
        "RegisterPacketBuffer" => {
            let cap = n(a.r8, MAX_FILE)?;
            check(m, a.rdx, cap, "write")?;
            let p = s.get(a.rcx)?;
            p.idle()?;
            p.buffer = Some((a.rdx, cap));
            Ok(())
        }
        "CopyVideoPacket" => {
            let p = s.get(a.rcx)?;
            p.ready()?;
            let (dst, cap) = p.buffer.ok_or(INVALID)?;
            // Video-only demux: same validation as `packets`, but no
            // audio packet list is built for a call that copies video.
            let video = p
                .movie
                .video_packet(p.cursor.position())
                .map_err(|_| INVALID)?;
            // Kept: this check guards the copy below, so an invalid
            // out-pointer still fails before any packet byte is copied.
            check(m, a.rdx, 8, "write")?;
            let end = dst.checked_add(video.len() as u64).ok_or(INVALID)?;
            if a.rdx < end && dst < a.rdx + 8 {
                return Err(INVALID);
            };
            copy(m, dst, cap as u64, video)?;
            put(m, a.rdx, video.len() as u64)
        }
        "AudioTrackInfo" => {
            let p = s.get(a.rcx)?;
            let info = audio_track_info(p, a.rdx)?;
            out(m, a.r8, &info)
        }
        "AudioPacketInfo" => {
            let p = s.get(a.rcx)?;
            p.ready()?;
            let packets = p.movie.packets(p.cursor.position()).map_err(|_| INVALID)?;
            let track = packets
                .audio
                .iter()
                .find(|x| x.track_id as u64 == a.rdx)
                .ok_or(EMPTY)?;
            out(
                m,
                a.r8,
                &[track.payload.len() as u64, track.decoded_bytes as u64],
            )
        }
        "CopyAudioPacket" => {
            let p = s.get(a.rcx)?;
            p.ready()?;
            let packets = p.movie.packets(p.cursor.position()).map_err(|_| INVALID)?;
            let track = packets
                .audio
                .iter()
                .find(|x| x.track_id as u64 == a.rdx)
                .ok_or(EMPTY)?;
            copy(m, a.r8, a.r9, track.payload)
        }
        "SetVolume" => {
            let p = s.get(a.rcx)?;
            if a.r8 > 32768 || !p.movie.tracks.iter().any(|t| t.id as u64 == a.rdx) {
                return Err(INVALID);
            };
            p.volumes.insert(a.rdx as u32, a.r8 as u32);
            Ok(())
        }
        "GetVolume" => {
            let p = s.get(a.rcx)?;
            if !p.movie.tracks.iter().any(|t| t.id as u64 == a.rdx) {
                return Err(INVALID);
            };
            put(
                m,
                a.r8,
                p.volumes.get(&(a.rdx as u32)).copied().unwrap_or(32768) as u64,
            )
        }
        "StartWorker" => s.start(u32::try_from(a.rcx).map_err(|_| INVALID)?),
        "SubmitPacketJob" => s.submit(a.rcx, &ids(m, a.rdx, a.r8)?, now),
        "WaitPacketJob" => s.wait_job(a.rcx),
        "RequestStopWorkers" => s.stop(&ids(m, a.rcx, a.rdx)?),
        "JoinWorkers" => s.join(&ids(m, a.rcx, a.rdx)?),
        _ => Err(NOT_IMPL),
    }
}
const OPS: &[&str] = &[
    "OpenMemory",
    "Close",
    "FreeGlobals",
    "PlatformInfo",
    "MovieInfo",
    "InspectFrame",
    "NextFrame",
    "Goto",
    "GetKeyFrame",
    "Pause",
    "SetWillLoop",
    "Wait",
    "ShouldSkip",
    "PacketInfo",
    "RegisterPacketBuffer",
    "CopyVideoPacket",
    "AudioPacketInfo",
    "CopyAudioPacket",
    "AudioTrackInfo",
    "SetVolume",
    "GetVolume",
    "StartWorker",
    "SubmitPacketJob",
    "WaitPacketJob",
    "RequestStopWorkers",
    "JoinWorkers",
];

// Wave 37: native-name control subset. Only handles issued by the explicit
// OpenMemory fixture are admitted; no native HBINK layout or decoder is assumed.
const WAVE37_DLL: &str = "Bink2Scarlett.dll";
const WAVE37_OPS: &[&str] = &[
    "BinkClose",
    "BinkGetKeyFrame",
    "BinkNextFrame",
    "BinkPause",
    "BinkSetWillLoop",
    "BinkWait",
    "BinkShouldSkip",
];
fn wave37_key(movie: &Movie, frame: u32, flags: u32) -> R<u64> {
    if frame == 0 || frame as usize > movie.frame_count() || flags & !131 != 0 || flags & 3 == 3 {
        return Err(INVALID);
    }
    let frame = frame as usize - 1;
    let exclusive = flags & 128 != 0;
    // Binary searches over the movie's precomputed keyframe index;
    // they select exactly the frames the previous linear scans found:
    // the nearest key at-or-before (or strictly before, when exclusive)
    // and at-or-after (strictly after, when exclusive) `frame`.
    let keys = movie.keyframes();
    let previous = keys
        [..keys.partition_point(|&k| (k as usize) < frame || (!exclusive && k as usize == frame))]
        .last();
    let previous = previous.map(|&i| i as usize);
    let next = keys
        .get(keys.partition_point(|&k| (k as usize) < frame || (exclusive && k as usize == frame)))
        .map(|&i| i as usize);
    let selected = match flags & 3 {
        0 => previous,
        1 => next,
        2 => match (previous, next) {
            (Some(p), Some(n)) => Some(if frame - p <= n - frame { p } else { n }),
            (p, n) => p.or(n),
        },
        _ => return Err(INVALID),
    };
    Ok(selected.map_or(0, |i| i as u64 + 1))
}
fn wave37_control(
    s: &mut State,
    name: &str,
    handle: u64,
    arg: u32,
    flags: u32,
    now: u64,
) -> R<u64> {
    if name == "BinkClose" {
        s.close(handle)?;
        return Ok(0);
    }
    let p = s.get(handle)?;
    match name {
        "BinkGetKeyFrame" => wave37_key(&p.movie, arg, flags),
        "BinkNextFrame" => {
            p.advance(now)?;
            Ok(0)
        }
        "BinkPause" => {
            p.idle()?;
            let previous = p.cursor.mode() == Mode::Paused;
            match arg {
                0 => p.cursor.resume(now),
                1 => p.cursor.pause(now),
                _ => return Err(INVALID),
            }
            .map_err(|_| INVALID)?;
            // Experimental desktop-style previous pause state return.
            Ok(u64::from(previous))
        }
        "BinkSetWillLoop" => {
            if arg > 1 {
                return Err(INVALID);
            }
            p.cursor.set_looping(arg != 0);
            p.open_flags =
                (p.open_flags & !W48_WILL_LOOP) | if arg != 0 { W48_WILL_LOOP } else { 0 };
            Ok(0)
        }
        "BinkWait" => Ok(u64::from(
            !p.cursor.due(&p.movie, now).map_err(|_| INVALID)?,
        )),
        // BINKNOSKIP on the open: never advise skipping (see dispatch).
        "BinkShouldSkip" if p.open_flags & W48_NO_SKIP != 0 => Ok(0),
        "BinkShouldSkip" => Ok(u64::from(
            p.cursor.should_skip(&p.movie, now).map_err(|_| INVALID)?,
        )),
        _ => Err(NOT_IMPL),
    }
}
// Native-name experimental subset, restricted to handles this service
// issued (fixture opens, or wave48 BinkOpen). No decoder or audio output
// is implied; the only native HBINK layout written is wave48's prefix.
const WAVE38_OPS: &[&str] = &["BinkGoto", "BinkSetVolume"];

fn wave38_control(
    s: &mut State,
    name: &str,
    handle: u64,
    arg: u32,
    flags_or_volume: u32,
    now: u64,
) -> R<u64> {
    let p = s.get(handle)?;
    match name {
        "BinkGoto" => {
            // Only unflagged seeks are supported. Do not guess quick-seek
            // flags or claim predictive video decoding.
            if arg == 0 || flags_or_volume != 0 {
                return Err(INVALID);
            }
            p.seek(arg as usize - 1, now)?;
            Ok(0)
        }
        "BinkSetVolume" => {
            // Match the existing fixture's bounded gain representation.
            // This stores gain only; compressed audio is not rendered.
            if flags_or_volume > 32768 || !p.movie.tracks.iter().any(|t| t.id == arg) {
                return Err(INVALID);
            }
            p.volumes.insert(arg, flags_or_volume);
            Ok(0)
        }
        _ => Err(NOT_IMPL),
    }
}

fn wave38_register(
    registry: &mut ImportRegistry,
    runtime: &Arc<ServicesState>,
    shared: &Arc<Mutex<State>>,
) {
    for &name in WAVE38_OPS {
        let shared = Arc::clone(shared);
        let runtime = Arc::clone(runtime);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().expect("Bink fixture state");
            let result = wave38_control(
                &mut s,
                name,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                runtime.clock.performance_count(),
            );
            match result {
                Ok(v) => {
                    if wave48_sync_handle(&s, a.rcx, m).is_err() {
                        return Err(crate::cpu::ExitReason::IllegalInstruction(0xfe));
                    }
                    Ok(v)
                }
                Err(_) => Err(crate::cpu::ExitReason::IllegalInstruction(0xfe)),
            }
        });
    }
}

fn wave37_register(
    registry: &mut ImportRegistry,
    runtime: &Arc<ServicesState>,
    shared: &Arc<Mutex<State>>,
) {
    for &name in WAVE37_OPS {
        let shared = Arc::clone(shared);
        let runtime = Arc::clone(runtime);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().expect("Bink fixture state");
            let hbink = s.movies.get(&a.rcx).and_then(|p| p.hbink);
            let result = wave37_control(
                &mut s,
                name,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                runtime.clock.performance_count(),
            );
            match result {
                Ok(v) => {
                    if name == "BinkClose" {
                        if let Some(addr) = hbink {
                            m.release_heap_allocation(PROCESS_HEAP, addr);
                        }
                    } else if wave48_sync_handle(&s, a.rcx, m).is_err() {
                        return Err(crate::cpu::ExitReason::IllegalInstruction(0xfe));
                    }
                    Ok(v)
                }
                Err(_) => Err(crate::cpu::ExitReason::IllegalInstruction(0xfe)),
            }
        });
    }
}

// Wave 46 packet-only operations. Keep the two synthetic descriptors for
// runtime_file_types_parts/part5.rs alongside the native open path.
const W46_OPEN_TAG: u32 = 0x5842_3436; // XB46
const W46_PLATFORM_TAG: u32 = 0x5842_5049; // XBPI
const W46_OPS: &[&str] = &[
    "BinkDoFrame",
    "BinkDoFrameAsync",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkGetPlatformInfo",
];
fn wave46_options(m: &GuestMemory, p: u64) -> R<usize> {
    // Private 16-byte descriptor: u32 tag, u32 version, u64 byte length.
    let b = read(m, p, 16)?;
    if u32::from_le_bytes(b[..4].try_into().unwrap()) != W46_OPEN_TAG
        || u32::from_le_bytes(b[4..8].try_into().unwrap()) != 1
    {
        return Err(NOT_IMPL);
    }
    n(u64::from_le_bytes(b[8..16].try_into().unwrap()), MAX_FILE)
}
fn wave46_sync(p: &mut Playback) -> R<u64> {
    p.idle()?;
    if p.cursor.mode() != Mode::Ready {
        return Err(BUSY);
    }
    p.inspect()?;
    // Fixture status only. This marks a compressed packet, not decoded pixels.
    Ok(0)
}
// performance_count ticks per second (100 ns ticks; see services clock).
const W46_TICKS_PER_SECOND: u64 = 10_000_000;
fn wave46_job_due(movie: &Movie, now: u64) -> u64 {
    // One frame interval, matching the presentation cadence movie
    // timestamps already use. Saturating: an extreme rate yields a due
    // instant no finite wait can reach early, never a wrap into the past.
    let interval = u128::from(movie.fps_den) * u128::from(W46_TICKS_PER_SECOND)
        / u128::from(movie.fps_num.max(1));
    now.saturating_add(u64::try_from(interval).unwrap_or(u64::MAX))
}
fn wave46_wait(s: &mut State, h: u64, timeout: i32, now: u64) -> R<u64> {
    let p = s.get(h)?;
    if timeout < -1 {
        return Err(INVALID);
    }
    if p.job.is_none() {
        // Settled: a ready packet reports finished immediately, for every
        // timeout including zero.
        return Ok(u64::from(p.ready().is_ok()));
    }
    if timeout == -1 {
        // INFINITE keeps the inline completion, deliberately: the caller
        // asked to wait without bound, so there is no finite budget for an
        // inline wait to overrun. `wait_job` here is deterministic O(1)
        // materialisation of the symbolic job (inspect the packet), not a
        // host sleep or spin, and parking instead would deadlock: the
        // fixture has no guest-thread wait entry or background worker to
        // signal completion, and GuestBlocked carries no deadline wake.
        s.wait_job(h)?;
        return Ok(1);
    }
    // Finite timeouts (including the zero poll) never block inline and
    // never complete the job early. This handler cannot park cooperatively
    // for the reason above, so it takes the non-blocking fallback: report
    // not-finished (0) promptly while `now` is before the job's due
    // instant, whatever the finite budget, and let the caller retry.
    // Once due, materialise the completion and report finished (1) even
    // for a zero poll, so repeated polls eventually advance instead of
    // reporting not-finished forever.
    let due = p.job.map_or(u64::MAX, |j| j.due);
    if now < due {
        return Ok(0);
    }
    s.wait_job(h)?;
    Ok(1)
}
fn wave46_dispatch(
    name: &str,
    s: &mut State,
    a: &Win64Args,
    m: &mut GuestMemory,
    now: u64,
) -> R<u64> {
    match name {
        "BinkGetPlatformInfo" => {
            // S32 selector, void *output. Scarlett selector values and output
            // sizes are unknown. Record the probe and report unavailable
            // without writing a speculative record into guest memory.
            if a.rcx as u32 != W46_PLATFORM_TAG {
                s.platform_query = Some((a.rcx as i32, a.rdx));
                return Ok(0);
            }
            // Same private capability record as existing PlatformInfo; last
            // field is zero to advertise no decoder or native audio output.
            out(
                m,
                a.rdx,
                &[1, MAX_FILE as u64, MAX_MOVIES as u64, MAX_WORKERS as u64, 0],
            )?;
            Ok(1)
        }
        "BinkDoFrame" => {
            wave46_sync(s.get(a.rcx)?)?;
            wave48_sync_handle(s, a.rcx, m)?;
            Ok(0)
        }
        "BinkDoFrameAsync" => {
            let worker = u32::try_from(a.rdx).map_err(|_| INVALID)?;
            // The guest started this id via `BinkStartAsyncThread`
            // (bink_workers pool), never via synthetic `StartWorker`;
            // adopt it before the strict submit check (see
            // `adopt_native_workers`).
            s.adopt_native_workers(&[worker])?;
            s.submit(a.rcx, &[worker], now)?;
            wave48_sync_handle(s, a.rcx, m)?;
            Ok(1)
        }
        "BinkDoFrameAsyncMulti" => {
            let workers = ids(m, a.rdx, a.r8 as u32 as u64)?;
            s.adopt_native_workers(&workers)?;
            s.submit(a.rcx, &workers, now)?;
            wave48_sync_handle(s, a.rcx, m)?;
            Ok(1)
        }
        "BinkDoFrameAsyncWait" => {
            let done = wave46_wait(s, a.rcx, a.rdx as u32 as i32, now)?;
            wave48_sync_handle(s, a.rcx, m)?;
            Ok(done)
        }
        _ => Err(NOT_IMPL),
    }
}
fn wave46_register(
    registry: &mut ImportRegistry,
    runtime: &Arc<ServicesState>,
    shared: &Arc<Mutex<State>>,
) {
    for &name in W46_OPS {
        let shared = Arc::clone(shared);
        let runtime = Arc::clone(runtime);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared
                .lock()
                .map_err(|_| crate::cpu::ExitReason::IllegalInstruction(0xfe))?;
            match wave46_dispatch(name, &mut s, a, m, runtime.clock.performance_count()) {
                Ok(v) => Ok(v),
                // Pointer/boolean-returning APIs can report failure normally.
                Err(_)
                    if matches!(
                        name,
                        "BinkGetPlatformInfo"
                            | "BinkDoFrameAsync"
                            | "BinkDoFrameAsyncMulti"
                            | "BinkDoFrameAsyncWait"
                    ) =>
                {
                    Ok(0)
                }
                // DoFrame's native failure/skip semantics are unverified; stop
                // instead of allowing a rejected request to appear successful.
                Err(_) => Err(crate::cpu::ExitReason::IllegalInstruction(0xfe)),
            }
        });
    }
}

// Wave 47: explicitly tagged external RGBA frames and guest I/O callbacks.
// None of these records are vendor SDK layouts; no compressed pixels are decoded.
const W47_FRAME: u64 = 0x58424631; // XBF1
const W47_FILE: u64 = 0x58424931; // XBI1
const W47_SOUND: u64 = 0x58425331; // XBS1
const W47_MAX_PCM: usize = 1024 * 1024;
const W47_LIMIT: crate::cpu::ExitReason = crate::cpu::ExitReason::IllegalInstruction(0xfe);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wave47Buffer {
    address: u64,
    pitch: usize,
    span: usize,
}
fn wave47_layout(width: u32, height: u32, pitch: usize) -> R<(usize, usize)> {
    let row = (width as usize).checked_mul(4).ok_or(INVALID)?;
    if row == 0 || height == 0 || pitch < row || !pitch.is_multiple_of(4) {
        return Err(INVALID);
    }
    let span = pitch
        .checked_mul(height as usize - 1)
        .and_then(|v| v.checked_add(row))
        .ok_or(INVALID)?;
    if span > MAX_FILE {
        return Err(OOM);
    }
    Ok((row, span))
}
fn wave47_disjoint(a: u64, an: usize, b: u64, bn: usize) -> bool {
    match (a.checked_add(an as u64), b.checked_add(bn as u64)) {
        (Some(ae), Some(be)) => ae <= b || be <= a,
        _ => false,
    }
}
// BINKFRAMEBUFFERS header from the public desktop SDK (dimhotepus/
// Bink-1-and-2-async-media-player, deps/bink/bink.h:237-247). Scarlett
// plane layout inferred from larp-game/src/hooks.rs:605-628,2044-2055:
// descriptor starts at player+88, FrameNum at player+108, Frames at +112.
// The older desktop SDK's four-plane, Allocate-first records do NOT fit.
// All integers little-endian. No evidence for fields beyond the third set.
const FRAME_HEADER: usize = 24;
const SET_BYTES: usize = 80;
const PLANE_BYTES: usize = 16;
const MAX_SETS: usize = 3;
const FRAME_BYTES: usize = FRAME_HEADER + MAX_SETS * SET_BYTES;

fn vendor_frames(p: &mut Playback, m: &mut GuestMemory, desc: u64, info: bool) -> R<u64> {
    let (w, h) = (p.movie.width, p.movie.height);
    // HLE policy: tightly sized 8-bit 4:2:0, ceil for odd chroma dimensions.
    // SDK padding, fifth-plane semantics and HDR allocation are unknown.
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let alpha = p.movie.flags & p.open_flags & 0x0010_0000 != 0;
    let chroma = p.open_flags & 0x0002_0000 == 0;
    let enabled = [p.open_flags & 0x200 == 0, chroma, chroma, alpha, false];
    // +0 TotalFrames (sets, not movie length), +4/+8 YA width/height,
    // +12/+16 cRcB width/height, +20 zero-based FrameNum. Three sets is
    // the title capacity. Start at set zero, never simulate decode flips.
    if info {
        check(m, desc, FRAME_BYTES, "write")?;
        let mut b = [0u8; FRAME_BYTES];
        for (word, v) in b
            .chunks_exact_mut(4)
            .zip([MAX_SETS as u32, w, h, cw, ch, 0])
        {
            word.copy_from_slice(&v.to_le_bytes());
        }
        for set in b[FRAME_HEADER..].chunks_exact_mut(SET_BYTES) {
            for (plane, allocate) in set.chunks_exact_mut(PLANE_BYTES).zip(enabled) {
                plane[8..12].copy_from_slice(&u32::from(allocate).to_le_bytes());
            }
        }
        m.write_bytes(desc, &b).map_err(|_| INVALID)?;
        return Ok(0);
    }
    p.idle()?;
    let b = read(m, desc, FRAME_BYTES)?;
    let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let count = word(0) as usize;
    if !(1..=MAX_SETS).contains(&count)
        || word(20) as usize >= count
        || [word(4), word(8), word(12), word(16)] != [w, h, cw, ch]
    {
        return Err(INVALID);
    }
    let mut planes = vec![[None; 5]; count];
    for (set, records) in planes.iter_mut().enumerate() {
        for (i, required) in enabled.into_iter().enumerate() {
            let at = FRAME_HEADER + SET_BYTES * set + PLANE_BYTES * i;
            // +0 Buffer u64, +8 Allocate i32, +12 BufferPitch u32
            // (pitch inferred from the remaining word). Assumed order
            // Y, cR, cB, A, unknown. Reject unsupported fifth-plane data.
            if word(at + 8) == 0 {
                if required {
                    return Err(INVALID);
                }
                continue;
            }
            if i == 4 {
                return Err(NOT_IMPL);
            }
            let address = u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
            let pitch = word(at + 12) as usize;
            let (width, height) = if matches!(i, 1 | 2) { (cw, ch) } else { (w, h) };
            if pitch < width as usize {
                return Err(SMALL);
            }
            let span = pitch
                .checked_mul(height as usize - 1)
                .and_then(|v| v.checked_add(width as usize))
                .ok_or(INVALID)?;
            check(m, address, span, "write")?;
            if !wave47_disjoint(desc, FRAME_BYTES, address, span) {
                return Err(INVALID);
            }
            records[i] = Some(Wave47Buffer {
                address,
                pitch,
                span,
            });
        }
    }
    // Publish only after validating every set. No decoder writes these ranges.
    p.registered_planes = planes;
    Ok(0)
}

fn wave47_frame_info(p: &Playback, m: &mut GuestMemory, dst: u64) -> R<u64> {
    let pitch = (p.movie.width as usize).checked_mul(4).ok_or(INVALID)?;
    let (_, span) = wave47_layout(p.movie.width, p.movie.height, pitch)?;
    // tag, version, width, height, minimum pitch, minimum span, format=1 (RGBA8)
    out(
        m,
        dst,
        &[
            W47_FRAME,
            1,
            p.movie.width as u64,
            p.movie.height as u64,
            pitch as u64,
            span as u64,
            1,
        ],
    )?;
    Ok(0)
}
fn wave47_register_frame(p: &mut Playback, m: &GuestMemory, desc: u64) -> R<u64> {
    p.idle()?;
    let b = read(m, desc, 32)?;
    let q = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    if q(0) != W47_FRAME {
        return Err(NOT_IMPL);
    }
    let (address, pitch, capacity) = (q(8), usize::try_from(q(16)).map_err(|_| INVALID)?, q(24));
    if address == 0 && pitch == 0 && capacity == 0 {
        p.wave47_buffer = None;
        return Ok(0);
    }
    let (_, span) = wave47_layout(p.movie.width, p.movie.height, pitch)?;
    if capacity < span as u64 {
        return Err(SMALL);
    }
    check(m, address, span, "write")?;
    if !wave47_disjoint(desc, 32, address, span) {
        return Err(INVALID);
    }
    p.wave47_buffer = Some(Wave47Buffer {
        address,
        pitch,
        span,
    });
    Ok(0)
}
fn wave47_copy_rgba(p: &mut Playback, m: &mut GuestMemory, src: u64, len: u64) -> R<u64> {
    p.idle()?;
    p.ready()?;
    let dst = p.wave47_buffer.ok_or(INVALID)?;
    let (row, span) = wave47_layout(p.movie.width, p.movie.height, dst.pitch)?;
    let height = p.movie.height as usize;
    let packed = row.checked_mul(height).ok_or(INVALID)?;
    if len != packed as u64 || span != dst.span {
        return Err(INVALID);
    }
    if !wave47_disjoint(src, packed, dst.address, span) {
        return Err(INVALID);
    }
    // Snapshot the source into the playback's reusable scratch (grown
    // once, then kept at capacity) and prevalidate every destination
    // row before committing, exactly as the previous fresh-buffer
    // version did. Reading into scratch has no guest-visible effect,
    // so it can happen before the destination row checks; the
    // destination is still untouched unless every row validates.
    if src == 0 {
        return Err(INVALID);
    }
    if p.rgba_scratch.len() < packed {
        p.rgba_scratch.resize(packed, 0);
    }
    let (data, dst_address, pitch) = {
        let scratch = &mut p.rgba_scratch[..packed];
        m.read_bytes(src, scratch).map_err(|_| INVALID)?;
        (scratch, dst.address, dst.pitch)
    };
    check(m, dst.address, span, "write")?;
    for y in 0..height {
        check(m, dst_address + (y * pitch) as u64, row, "write")?;
    }
    for (y, pixels) in data.chunks_exact(row).enumerate() {
        m.write_bytes(dst_address + (y * pitch) as u64, pixels)
            .map_err(|_| INVALID)?;
    }
    Ok(0)
}

#[derive(Clone, Copy)]
enum Wave47Action {
    File { dst: u64, len: usize, now: u64 },
    Pcm { frames: u64 },
}
struct Wave47Pending {
    state: Arc<Mutex<State>>,
    action: Wave47Action,
    active: bool,
}
impl Drop for Wave47Pending {
    fn drop(&mut self) {
        if self.active
            && let Ok(mut s) = self.state.lock()
        {
            s.wave47_busy = false;
        }
    }
}
impl crate::imports::CallbackTask for Wave47Pending {
    fn resume(
        &mut self,
        value: u64,
        _: u64,
        m: &mut GuestMemory,
    ) -> Result<crate::imports::CallbackStep, crate::cpu::ExitReason> {
        let mut s = self.state.lock().map_err(|_| W47_LIMIT)?;
        let result = match self.action {
            Wave47Action::File { dst, len, now } => {
                if value != len as u64 {
                    0
                } else {
                    read(m, dst, len).and_then(|b| s.open(&b, now)).unwrap_or(0)
                }
            }
            Wave47Action::Pcm { frames } => {
                // Return only a validated count reported by the guest sink.
                if value > frames { 0 } else { value }
            }
        };
        s.wave47_busy = false;
        self.active = false;
        Ok(crate::imports::CallbackStep::Return(result))
    }
}
fn wave47_configure(
    s: &mut State,
    m: &GuestMemory,
    file: bool,
    entry: u64,
    context: u64,
) -> R<u64> {
    if s.wave47_busy || !s.movies.is_empty() {
        return Err(BUSY);
    }
    let value = if entry == 0 {
        if context != 0 {
            return Err(INVALID);
        }
        None
    } else {
        m.fetch_instruction_byte(entry).map_err(|_| INVALID)?;
        Some((entry, context))
    };
    if file {
        s.wave47_file = value;
    } else {
        s.wave47_sound = value;
    }
    Ok(0)
}
fn wave47_register(
    registry: &mut ImportRegistry,
    runtime: &Arc<ServicesState>,
    shared: &Arc<Mutex<State>>,
) {
    for (name, info) in [
        ("BinkGetFrameBuffersInfo", true),
        ("BinkRegisterFrameBuffers", false),
    ] {
        let shared = Arc::clone(shared);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().map_err(|_| W47_LIMIT)?;
            let p = s.get(a.rcx).map_err(|_| W47_LIMIT)?;
            // Only the synthetic OpenCallbackMemory test uses tagged RGBA.
            // Native two-argument calls leave R8 unspecified, even if it
            // happens to contain the old tag.
            let result = if p.hbink.is_some() && !info {
                // `BinkRegisterFrameBuffers` returns `void` in the public
                // Bink header (as does `BinkGetFrameBuffersInfo`); larp
                // leaves frame buffers to the real DLL, which evidenced no
                // failure-code contract. A pitch/dimension/descriptor
                // mismatch is a fixture-side validation rejection
                // (`vendor_frames` keeps the previous registration
                // untouched), so report it in the log and return normally
                // (rax=0, ignored by a void caller) instead of trapping
                // 0xFE on what is most likely this fixture's inferred
                // Scarlett plane layout disagreeing with the title. The
                // synthetic tagged-RGBA path below keeps its trap.
                match vendor_frames(p, m, a.rdx, info) {
                    Ok(v) => Ok(v),
                    Err(e) => {
                        eprintln!(
                            "[bink] BinkRegisterFrameBuffers rejected descriptor (pitch/dimension/buffer validation, fixture code {e:#x}); returning normally, no planes registered"
                        );
                        Ok(0)
                    }
                }
            } else if p.hbink.is_some() {
                vendor_frames(p, m, a.rdx, info)
            } else if a.r8 != W47_FRAME {
                Err(INVALID)
            } else if info {
                wave47_frame_info(p, m, a.rdx)
            } else {
                wave47_register_frame(p, m, a.rdx)
            };
            result.map_err(|_| W47_LIMIT)
        });
    }
    for (name, file, tag) in [
        ("BinkSetOSFileCallbacks", true, W47_FILE),
        ("BinkSetSoundSystem", false, W47_SOUND),
    ] {
        let shared = Arc::clone(shared);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            if a.rcx != tag {
                if file {
                    // Opaque OS callbacks table in RCX. Its slots are unknown.
                    // Keep it separate from the fixture's callable (entry, context).
                    if a.rcx == 0 && a.rdx != 0 {
                        return Err(W47_LIMIT);
                    }
                    shared.lock().map_err(|_| W47_LIMIT)?.os_file_callbacks =
                        (a.rcx != 0).then_some(a.rcx);
                    return Ok(0);
                }
                let registration = wave48_parse_sound_registration(m, a.rcx, a.rdx);
                let mut s = shared.lock().map_err(|_| W47_LIMIT)?;
                if registration.first_arg == 0 {
                    // Null open clears the title's sound system (the
                    // oracle forwards this shape unchanged); flush any
                    // previous registration instead of trapping.
                    s.wave48_sound = None;
                    eprintln!(
                        "[bink] BinkSetSoundSystem cleared (null open, param={:#x}); no PCM submitted",
                        registration.second_arg,
                    );
                    return Ok(0);
                }
                s.wave48_sound = Some(registration);
                eprintln!(
                    "[bink] BinkSetSoundSystem registered first_arg={:#x} second_arg={:#x} first_arg_is_code={} leading_qwords={:#x?} read={} (BINKSND layout unverified for Bink2Scarlett; sound-open not invoked, no PCM submitted)",
                    registration.first_arg,
                    registration.second_arg,
                    registration.first_arg_is_code,
                    registration.leading_qwords,
                    registration.leading_qwords_read,
                );
                return Ok(0);
            }
            let mut s = shared.lock().map_err(|_| W47_LIMIT)?;
            wave47_configure(&mut s, m, file, a.rdx, a.r8).map_err(|_| W47_LIMIT)
        });
    }
    let s = Arc::clone(shared);
    registry.register_with_status(
        DLL,
        "SubmitExternalRgba",
        ServiceStatus::Partial,
        move |a, _, m| {
            let mut st = s.lock().map_err(|_| W47_LIMIT)?;
            let result = st
                .get(a.rcx)
                .and_then(|p| wave47_copy_rgba(p, m, a.rdx, a.r8));
            Ok(result.unwrap_or_else(|e| e))
        },
    );
    let s = Arc::clone(shared);
    let clock = Arc::clone(runtime);
    registry.register_callback_task(
        DLL,
        "OpenCallbackMemory",
        ServiceStatus::Partial,
        move |a, _, m, _| {
            use crate::imports::CallbackStart;
            let mut st = s.lock().map_err(|_| W47_LIMIT)?;
            let Some((entry, context)) = st.wave47_file else {
                return Ok(CallbackStart::Return(0));
            };
            let Ok(len) = n(a.rdx, MAX_FILE) else {
                return Ok(CallbackStart::Return(0));
            };
            if st.wave47_busy
                || st.movies.len() >= MAX_MOVIES
                || st.total.checked_add(len).is_none_or(|v| v > MAX_TOTAL)
                || check(m, a.rcx, len, "write").is_err()
                || check(m, a.rcx, len, "read").is_err()
                || m.fetch_instruction_byte(entry).is_err()
            {
                return Ok(CallbackStart::Return(0));
            }
            st.wave47_busy = true;
            Ok(CallbackStart::Call {
                task: Box::new(Wave47Pending {
                    state: Arc::clone(&s),
                    action: Wave47Action::File {
                        dst: a.rcx,
                        len,
                        now: clock.clock.performance_count(),
                    },
                    active: true,
                }),
                entry,
                args: [context, a.rcx, a.rdx, 0],
            })
        },
    );
    let s = Arc::clone(shared);
    registry.register_callback_task(
        DLL,
        "SubmitExternalPcm",
        ServiceStatus::Partial,
        move |a, _, m, _| {
            use crate::imports::CallbackStart;
            let mut st = s.lock().map_err(|_| W47_LIMIT)?;
            let Some((entry, context)) = st.wave47_sound else {
                return Ok(CallbackStart::Return(0));
            };
            // Interleaved signed little-endian PCM16, mono/stereo, 8-192 kHz.
            let (frames, channels, rate) = (a.rdx, a.r8, a.r9);
            let bytes = frames
                .checked_mul(channels)
                .and_then(|v| v.checked_mul(2))
                .and_then(|v| usize::try_from(v).ok());
            if st.wave47_busy
                || !matches!(channels, 1 | 2)
                || !(8000..=192000).contains(&rate)
                || bytes.is_none_or(|v| {
                    v == 0 || v > W47_MAX_PCM || check(m, a.rcx, v, "read").is_err()
                })
                || m.fetch_instruction_byte(entry).is_err()
            {
                return Ok(CallbackStart::Return(0));
            }
            st.wave47_busy = true;
            // Packed format: high 32 bits sample rate, low 32 bits channels.
            Ok(CallbackStart::Call {
                task: Box::new(Wave47Pending {
                    state: Arc::clone(&s),
                    action: Wave47Action::Pcm { frames },
                    active: true,
                }),
                entry,
                args: [context, a.rcx, frames, (rate << 32) | channels],
            })
        },
    );
}

// Wave 48: native-name BinkOpen. The guest-visible HBINK prefix written
// here is only the head of the movie struct the title itself reads:
// width, height, frames, frame numbers, rates, read error and open
// flags (open_flags at 0x20, WILL_LOOP 0x80), the layout recorded in
// larp's bink skipper. Frame numbers are 1-based; nothing past byte 36
// is assumed or written, and no frame or audio data is decoded. Per-track
// audio formats are recorded on the playback for a future decoder, and
// guest sound-open is not invoked (see Wave48SoundRegistration). The
// movie bytes come from a bounded guest memory span or the synthetic drive.
const W48_WILL_LOOP: u32 = 0x80;
/// `BINKNOSKIP` (public Bink header): do not skip frames when falling
/// behind, so `BinkShouldSkip` always reports false for such a movie.
const W48_NO_SKIP: u32 = 0x0008_0000;
/// Open modes this fixture cannot service at all: `BINKSIMULATE`
/// (0x0040_0000), `BINKFILEHANDLE` (0x0080_0000, the source argument is a
/// file handle, not a name or memory pointer) and `BINKIOPROCESSOR`
/// (0x0200_0000, custom guest I/O callbacks). Opens naming any of them
/// fail closed (null handle) instead of silently reading the wrong source.
const UNSUPPORTED_OPEN_IO: u32 = 0x0040_0000 | 0x0080_0000 | 0x0200_0000;
const W48_HBINK_BYTES: usize = 64;
const W48_HBINK_PREFIX: usize = 36;
const W48_LIMIT: crate::cpu::ExitReason = crate::cpu::ExitReason::IllegalInstruction(0xfe);

fn wave48_prefix(p: &Playback) -> [u32; 9] {
    let frames = p.movie.frame_count() as u32;
    let frame_num = (p.cursor.position() as u32 + 1).min(frames).max(1);
    [
        p.movie.width,
        p.movie.height,
        frames,
        frame_num,
        p.last_frame.min(frames),
        p.movie.fps_num,
        p.movie.fps_den,
        0,
        p.open_flags,
    ]
}
fn wave48_sync(p: &Playback, m: &mut GuestMemory) -> R<()> {
    let Some(addr) = p.hbink else {
        return Ok(());
    };
    let mut b = [0u8; W48_HBINK_PREFIX];
    for (i, v) in wave48_prefix(p).iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    // The write validates the span whole before copying, so the
    // previous separate pre-validation only repeated that resolver
    // walk on every (possibly polled) control call. The prefix is
    // still rewritten on every call, preserving the exact failure
    // behaviour for an unmapped HBINK address.
    m.write_bytes(addr, &b).map_err(|_| INVALID)
}
fn wave48_sync_handle(s: &State, handle: u64, m: &mut GuestMemory) -> R<()> {
    wave48_sync(s.movies.get(&handle).ok_or(INVALID)?, m)
}
fn wave48_ansi_name(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&c| c == 0)?;
    let text = std::str::from_utf8(&bytes[..end]).ok()?;
    if text.is_empty() {
        return None;
    }
    let path = text.replace('/', "\\").to_ascii_lowercase();
    // The package volume root is spelled with any drive letter (the
    // title's package drive is `G:`) or one of the package schemes, as
    // in the kernel32 path readers (`files_parts/paths.rs`): strip the
    // prefix so the remaining parts resolve to the drive's bare key.
    // Keeping a `g:`/`platform:` component made every such name miss
    // `file_contents` and the open fail with a null handle.
    let path = path
        .strip_prefix("platform:")
        .or_else(|| path.strip_prefix("xg:"))
        .unwrap_or(&path);
    let path = if path.len() >= 2
        && path.as_bytes()[0].is_ascii_alphabetic()
        && path.as_bytes()[1] == b':'
    {
        &path[2..]
    } else {
        path
    };
    let path = path.strip_prefix('\\').unwrap_or(path);
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\\"))
    }
}
fn wave48_read_name(m: &GuestMemory, addr: u64) -> Option<String> {
    if addr == 0 {
        return None;
    }
    // Fast path: one validated 260-byte read instead of up to 260
    // single-byte reads. When the name ends near an unmapped page
    // the bulk read fails where the byte loop would have stopped at
    // the NUL first, so fall back to the byte loop, which reproduces
    // the original result exactly (including `None` on the first
    // unreadable byte before any NUL).
    let mut bulk = [0u8; 260];
    if m.read_bytes(addr, &mut bulk).is_ok() {
        return wave48_ansi_name(&bulk);
    }
    let mut bytes = Vec::new();
    for i in 0..260u64 {
        let byte = m.read_u8(addr.checked_add(i)?).ok()?;
        bytes.push(byte);
        if byte == 0 {
            break;
        }
    }
    wave48_ansi_name(&bytes)
}
fn wave48_rollback(s: &mut State, m: &mut GuestMemory, handle: u64) {
    let addr = s.movies.get(&handle).and_then(|p| p.hbink);
    let _ = s.close(handle);
    if let Some(addr) = addr {
        m.release_heap_allocation(PROCESS_HEAP, addr);
    }
}
const FROM_MEMORY: u32 = 0x0400_0000;

#[derive(Default)]
struct OpenOptions {
    offset: u64,
    rate: Option<(u32, u32)>,
    tracks: Option<Vec<u32>>,
}

// Assumed Win64 BINK_OPEN_OPTIONS from the public desktop header
// https://github.com/dimhotepus/Bink-1-and-2-async-media-player/blob/master/deps/bink/bink.h#L529-L565
// Scarlett extensions unknown. Read only fields selected by flags. +0 u64
// FileOffset, +8/+12 signed ForceRate/Div, +16 IOBufferSize, +20 Simulate,
// +24 TotTracks, +28 padding, +32 TrackNums pointer, +40 UserOpen pointer.
// Buffer sizing has no effect on the resident copy. Simulated I/O, OS
// handles and custom I/O processors cannot be serviced by this path.
fn open_options(m: &GuestMemory, ptr: u64, flags: u32) -> R<OpenOptions> {
    if flags & UNSUPPORTED_OPEN_IO != 0 {
        return Err(NOT_IMPL);
    }
    let mut opt = OpenOptions::default();
    if ptr == 0 {
        return if flags & (0x20 | 0x1000 | 0x4000) == 0 {
            Ok(opt)
        } else {
            Err(INVALID)
        };
    }
    let word = |i| {
        m.read_u32(ptr.checked_add(i).ok_or(INVALID)?)
            .map_err(|_| INVALID)
    };
    if flags & 0x20 != 0 {
        opt.offset = m.read_u64(ptr).map_err(|_| INVALID)?;
    }
    if flags & 0x1000 != 0 {
        let (num, den) = (word(8)?, word(12)?);
        if num as i32 <= 0 || den as i32 <= 0 {
            return Err(INVALID);
        }
        opt.rate = Some((num, den));
    }
    if flags & 0x4000 != 0 {
        let count = word(24)? as usize;
        if count > 32 {
            return Err(INVALID);
        }
        let mut tracks = Vec::with_capacity(count);
        if count != 0 {
            let at = m
                .read_u64(ptr.checked_add(32).ok_or(INVALID)?)
                .map_err(|_| INVALID)?;
            for id in read(m, at, count * 4)?.chunks_exact(4) {
                tracks.push(u32::from_le_bytes(id.try_into().unwrap()));
            }
        }
        opt.tracks = Some(tracks);
    }
    Ok(opt)
}

fn native_open(
    s: &mut State,
    m: &mut GuestMemory,
    a: &Win64Args,
    with_options: bool,
    now: u64,
    file: impl FnOnce(&str) -> Option<Vec<u8>>,
) -> R<u64> {
    // Win64: Open(source, flags) or OpenWithOptions(source, options, flags).
    let (ptr, flags) = if with_options {
        (a.rdx, a.r8 as u32)
    } else {
        (0, a.rdx as u32)
    };
    if with_options && flags == W46_OPEN_TAG {
        let len = wave46_options(m, ptr)?;
        return s.open(&read(m, a.rcx, len)?, now);
    }
    let opt = if with_options {
        open_options(m, ptr, flags)?
    } else {
        // Plain BinkOpen has no options struct. Its BINKFILEOFFSET
        // (0x20), BINKFRAMERATE (0x1000) and BINKSNDTRACK (0x4000) bits
        // name values previously set through BinkSetFileOffset /
        // BinkSetFrameRate / BinkSetSoundTrack, none of which this
        // fixture registers; their unset defaults (file offset 0,
        // container frame rate, every track) therefore apply instead of
        // failing the open for want of a struct that was never passed.
        // The unsupported-IO-mode rejection is shared with the options
        // path, and BinkOpenWithOptions with a null struct plus those
        // bits still fails in `open_options` above.
        if flags & UNSUPPORTED_OPEN_IO != 0 {
            return Err(NOT_IMPL);
        }
        OpenOptions::default()
    };
    let bytes = if flags & FROM_MEMORY != 0 {
        if a.rcx == 0 {
            return Err(INVALID);
        }
        let src = a.rcx.checked_add(opt.offset).ok_or(INVALID)?;
        let header = read(m, src, 8)?;
        let len = Movie::declared_size(&header).map_err(|_| INVALID)?;
        check(m, src, len, "read")?;
        read(m, src, len)?
    } else {
        let name = wave48_read_name(m, a.rcx).ok_or(INVALID)?;
        if s.os_file_callbacks.is_some() {
            // The fixture accepted `BinkSetOSFileCallbacks` without
            // invoking it (see wave47_register): the registered guest
            // callbacks are never called on this path, and the name is
            // read from the synthetic drive instead. Log the divergence
            // once per open so a synthetic run whose only copy of the
            // movie is reachable through the title's callbacks is
            // diagnosable; on the real-DLL path the guest callbacks run
            // as guest code and this fixture code never executes.
            eprintln!(
                "[bink] BinkOpen name={name:?}: title-registered OS file callbacks are not invoked by the fallback fixture; reading the synthetic drive directly"
            );
        }
        let bytes = file(&name).ok_or(INVALID)?;
        if opt.offset == 0 {
            bytes
        } else {
            let tail = bytes
                .get(usize::try_from(opt.offset).map_err(|_| INVALID)?..)
                .ok_or(INVALID)?;
            let len = Movie::declared_size(tail).map_err(|_| INVALID)?;
            tail.get(..len).ok_or(INVALID)?.to_vec()
        }
    };
    if bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err(INVALID);
    }
    let addr = m
        .map_heap_allocation(PROCESS_HEAP, W48_HBINK_BYTES)
        .map_err(|_| OOM)?;
    if let Err(e) = s.open_at(&bytes, now, addr, flags, true) {
        m.release_heap_allocation(PROCESS_HEAP, addr);
        return Err(e);
    }
    let playback = s.get(addr)?;
    if let Some((num, den)) = opt.rate {
        playback.movie.fps_num = num;
        playback.movie.fps_den = den;
    }
    if let Some(tracks) = opt.tracks {
        playback
            .sound_negotiations
            .retain(|t| tracks.contains(&t.track_id));
    }
    if let Err(e) = wave48_sync_handle(s, addr, m) {
        wave48_rollback(s, m, addr);
        return Err(e);
    }
    wave48_log_sound_negotiations(s, addr);
    Ok(addr)
}

/// Combined-counter line for the first fallback-fixture open: the
/// fixture count (`bink_open_calls` in `ServicesState`) beside the
/// real-image hit count from `module_store`, so one grep shows which
/// path served the open. The real count stays 0 here by construction
/// (this closure only runs on the fixture path); its value on the
/// real path is observable only via the scheduler milestone line.
fn bink_open_fixture_log_line(fixture_calls: u64, real_hits: u64) -> String {
    format!(
        "[bink-open] path=fixture bink_open_calls={fixture_calls} bink_real_open_hits={real_hits}"
    )
}

fn wave48_register(
    registry: &mut ImportRegistry,
    runtime: &Arc<ServicesState>,
    shared: &Arc<Mutex<State>>,
) {
    let first_open_logged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (name, with_options) in [("BinkOpen", false), ("BinkOpenWithOptions", true)] {
        let shared = Arc::clone(shared);
        let runtime = Arc::clone(runtime);
        let first_open_logged = Arc::clone(&first_open_logged);
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let fixture_calls = runtime
                .bink_open_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if !first_open_logged.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "{}",
                    bink_open_fixture_log_line(
                        fixture_calls,
                        crate::module_store::bink_real_open_hits()
                    )
                );
            }
            let mut s = shared.lock().map_err(|_| W48_LIMIT)?;
            Ok(native_open(
                &mut s,
                m,
                a,
                with_options,
                runtime.clock.performance_count(),
                |path| runtime.file_contents(path),
            )
            .unwrap_or(0))
        });
    }
}

/// Binding priority: the native-name registrations below (under
/// `Bink2Scarlett.dll`, including wave48 `BinkOpen`) are fallback-only.
/// Package startup and runtime-load preparation resolve a package image's
/// own exports first and consult this registry only for slots the package
/// graph could not resolve, and `GetProcAddress` on a registered guest
/// image is authoritative for its parsed export table. So when the title's
/// real `Bink2Scarlett.dll` is loaded (auto-package/`--package`, or admitted
/// as a runtime image), its exports — `BinkOpenWithOptions` included —
/// win and this fixture never shadows them; the fixture serves only runs
/// where no such image is present.
///
/// Beside-executable admission, outside these files, is verified to
/// match: CLI auto-package discovery exempts `bink2scarlett.dll` from
/// its host-served test (`crates/cli/src/runner.rs`, `is_served`), the
/// loader's `PACKAGE_PREFERRED_MODULES`/`admit_beside_exe` path admits
/// the real file beside the executable with an export-identity check,
/// and package-first binding (package startup and runtime-load
/// preparation) resolves its exports from the image. The fixture
/// therefore serves only runs where no real image was admitted (no
/// such file beside the executable and none explicitly packaged).
/// When a registry is instead
/// constructed with this module as an explicit image provider
/// (`ImportRegistry::with_image_providers`), the native-name
/// registrations are skipped entirely below: the fixture must neither
/// claim the selected image's exports nor panic against the provider
/// check. The synthetic `xenora_bink_fixture.dll` surface registers
/// under a different module name and is unaffected either way.
pub(super) fn register(registry: &mut ImportRegistry, runtime: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(State::default()));
    if !registry.is_image_provider(WAVE37_DLL) {
        wave37_register(registry, runtime, &shared);
        wave38_register(registry, runtime, &shared);
        wave46_register(registry, runtime, &shared);
        wave47_register(registry, runtime, &shared);
        wave48_register(registry, runtime, &shared);
    }
    for &name in OPS {
        let s = Arc::clone(&shared);
        let clock = Arc::clone(runtime);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = s.lock().expect("Bink fixture state");
            Ok(
                dispatch(name, &mut s, a, m, clock.clock.performance_count())
                    .err()
                    .unwrap_or(0),
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave38_audio_fixture() -> Vec<u8> {
        // Three synthetic packets, one track, no copyrighted media payload.
        let mut b = vec![0; 108];
        b[..4].copy_from_slice(b"KB2f");
        for (pos, v) in [
            (4, 100u32),
            (8, 3),
            (12, 12),
            (16, 3),
            (20, 16),
            (24, 16),
            (28, 25),
            (32, 1),
            (40, 1),
            (44, 16),
            (52, 7),
            (56, 73),
            (60, 84),
            (64, 97),
            (68, 108),
        ] {
            b[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[48..50].copy_from_slice(&8000u16.to_le_bytes());
        for i in 0..3 {
            let pos = 72 + 12 * i;
            b[pos..pos + 4].copy_from_slice(&6u32.to_le_bytes());
            b[pos + 4..pos + 8].copy_from_slice(&8u32.to_le_bytes());
            b[pos + 8..pos + 12].copy_from_slice(&[8, 9, i as u8, 42]);
        }
        b
    }

    #[test]
    fn wave47_layout_bounds() {
        assert_eq!(wave47_layout(16, 16, 64), Ok((64, 1024)));
        assert_eq!(wave47_layout(16, 16, 68), Ok((64, 1084)));
        assert_eq!(wave47_layout(16, 16, 60), Err(INVALID));
        assert_eq!(wave47_layout(16, 16, 65), Err(INVALID));
        assert_eq!(wave47_layout(0, 1, 4), Err(INVALID));
        assert_eq!(wave47_layout(8192, 8192, 32768), Err(OOM));
        assert!(!wave47_disjoint(u64::MAX, 4, 0, 1));
        assert!(wave47_disjoint(8, 8, 16, 8));
        assert!(!wave47_disjoint(8, 8, 15, 8));
    }

    #[test]
    fn wave46_sync_packet_lifecycle() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        let p = s.get(h).unwrap();
        assert_eq!(wave46_sync(p), Ok(0));
        assert_eq!(p.ready(), Ok(()));
        assert_eq!(p.advance(0), Ok(true));
        assert_eq!(p.ready(), Err(EMPTY));
        p.cursor.pause(1).unwrap();
        assert_eq!(wave46_sync(p), Err(BUSY));
        assert_eq!(p.ready(), Err(EMPTY));
    }
    #[test]
    fn wave46_async_poll_and_completion() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.submit(h, &[1], 0).unwrap();
        assert_eq!(wave46_sync(s.get(h).unwrap()), Err(BUSY));
        assert_eq!(wave46_wait(&mut s, h, -2, 0), Err(INVALID));
        assert_eq!(wave46_wait(&mut s, h, 0, 0), Ok(0));
        assert!(s.get(h).unwrap().job.is_some());
        assert_eq!(wave46_wait(&mut s, h, -1, 0), Ok(1));
        assert!(s.get(h).unwrap().job.is_none());
        assert_eq!(wave46_wait(&mut s, h, 0, 0), Ok(1));
        assert_eq!(s.get(h).unwrap().advance(0), Ok(true));
        assert_eq!(wave46_wait(&mut s, h, 0, 0), Ok(0));
        assert_eq!(wave46_wait(&mut s, 0, -1, 0), Err(INVALID));
    }

    #[test]
    fn wave46_finite_timeout_returns_promptly_and_poll_completes_at_due() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        // Submitted at t=1000; the fixture movie runs at 25 fps, so its
        // one-frame-interval due instant is 400_000 ticks later.
        s.submit(h, &[1], 1_000).unwrap();
        let due = s.get(h).unwrap().job.unwrap().due;
        assert_eq!(due, 401_000);
        // A large finite timeout before due must return promptly with
        // not-finished and must not complete the job inline (the old
        // behaviour completed it regardless of the budget).
        let started = std::time::Instant::now();
        assert_eq!(wave46_wait(&mut s, h, 60_000, 1_000), Ok(0));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(s.get(h).unwrap().job.is_some());
        // A zero-time poll before due also reports not-finished without
        // advancing the job.
        assert_eq!(wave46_wait(&mut s, h, 0, due - 1), Ok(0));
        assert!(s.get(h).unwrap().job.is_some());
        // Repeated polls eventually report finished at/after due, even
        // for a zero timeout, and the packet becomes ready.
        assert_eq!(wave46_wait(&mut s, h, 0, due), Ok(1));
        assert!(s.get(h).unwrap().job.is_none());
        assert_eq!(s.get(h).unwrap().ready(), Ok(()));
        // A finite timeout at/after due on a fresh job likewise completes
        // (never before its due instant).
        assert_eq!(s.get(h).unwrap().advance(due), Ok(true));
        s.submit(h, &[1], due).unwrap();
        let due2 = s.get(h).unwrap().job.unwrap().due;
        assert_eq!(wave46_wait(&mut s, h, 1, due2 - 1), Ok(0));
        assert!(s.get(h).unwrap().job.is_some());
        assert_eq!(wave46_wait(&mut s, h, 1, due2), Ok(1));
        assert!(s.get(h).unwrap().job.is_none());
    }

    #[test]
    fn wave38_seek_invalidates_packet_and_preserves_pause() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.get(h).unwrap().inspect().unwrap();
        s.get(h).unwrap().cursor.pause(10).unwrap();
        assert_eq!(wave38_control(&mut s, "BinkGoto", h, 3, 0, 20), Ok(0));
        let p = s.get(h).unwrap();
        assert_eq!(p.cursor.position(), 2);
        assert_eq!(p.cursor.mode(), Mode::Paused);
        assert_eq!(p.cursor.generation(), 1);
        assert_eq!(p.ready(), Err(EMPTY));
        assert_eq!(
            wave38_control(&mut s, "BinkGoto", h, 0, 0, 20),
            Err(INVALID)
        );
        assert_eq!(
            wave38_control(&mut s, "BinkGoto", h, 4, 0, 20),
            Err(INVALID)
        );
        assert_eq!(
            wave38_control(&mut s, "BinkGoto", h, 1, 1, 20),
            Err(INVALID)
        );
        assert_eq!(s.get(h).unwrap().cursor.position(), 2);
        assert_eq!(s.get(h).unwrap().cursor.generation(), 1);
    }

    #[test]
    fn wave38_seek_busy_and_invalid_handle() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.submit(h, &[1], 0).unwrap();
        assert_eq!(wave38_control(&mut s, "BinkGoto", h, 3, 0, 0), Err(BUSY));
        assert_eq!(s.get(h).unwrap().cursor.position(), 0);
        assert_eq!(wave38_control(&mut s, "BinkGoto", 0, 1, 0, 0), Err(INVALID));
        s.wait_job(h).unwrap();
        assert_eq!(wave38_control(&mut s, "BinkGoto", h, 3, 0, 0), Ok(0));
    }

    #[test]
    fn wave38_volume_is_bounded_and_movie_local() {
        let mut s = State::default();
        let bytes = wave38_audio_fixture();
        let h = s.open(&bytes, 0).unwrap();
        let other = s.open(&bytes, 0).unwrap();
        assert_eq!(
            wave38_control(&mut s, "BinkSetVolume", h, 7, 16384, 0),
            Ok(0)
        );
        assert_eq!(s.get(h).unwrap().volumes.get(&7), Some(&16384));
        assert!(s.get(other).unwrap().volumes.is_empty());
        assert_eq!(
            wave38_control(&mut s, "BinkSetVolume", h, 7, 32769, 0),
            Err(INVALID)
        );
        assert_eq!(
            wave38_control(&mut s, "BinkSetVolume", h, 7, u32::MAX, 0),
            Err(INVALID)
        );
        assert_eq!(
            wave38_control(&mut s, "BinkSetVolume", h, 8, 1, 0),
            Err(INVALID)
        );
        assert_eq!(s.get(h).unwrap().volumes.get(&7), Some(&16384));
        assert_eq!(wave38_control(&mut s, "BinkSetVolume", h, 7, 0, 0), Ok(0));
        assert_eq!(s.get(h).unwrap().volumes.get(&7), Some(&0));
        assert_eq!(
            wave38_control(&mut s, "BinkSetVolume", h, 7, 32768, 0),
            Ok(0)
        );
    }

    #[test]
    fn audio_track_info_negotiates_format_before_first_frame() {
        let mut s = State::default();
        let h = s.open(&wave38_audio_fixture(), 0).unwrap();
        // Negotiation needs no inspected packet, unlike AudioPacketInfo.
        assert_eq!(s.get(h).unwrap().ready(), Err(EMPTY));
        assert_eq!(
            audio_track_info(s.get(h).unwrap(), 7),
            Ok([7, 8000, 1, 16, 0])
        );
        assert_eq!(audio_track_info(s.get(h).unwrap(), 8), Err(EMPTY));
        assert_eq!(bink_audio_channels(0x2000), 2);
        assert_eq!(bink_audio_channels(0), 1);
        // The DCT bit (0x1000) alone does not make a track stereo.
        assert_eq!(bink_audio_channels(0x1000), 1);
        // Stereo + DCT track flags (bytes 50..52 in the fixture header)
        // are reported raw alongside the derived channel count.
        let mut bytes = wave38_audio_fixture();
        bytes[50..52].copy_from_slice(&0x3000u16.to_le_bytes());
        let h2 = s.open(&bytes, 0).unwrap();
        assert_eq!(
            audio_track_info(s.get(h2).unwrap(), 7),
            Ok([7, 8000, 2, 16, 0x3000])
        );
    }

    #[test]
    fn wave48_sound_negotiations_follow_audio_track_info() {
        let mut s = State::default();
        assert_eq!(s.wave48_sound, None);
        let h = s.open(&wave38_audio_fixture(), 0).unwrap();
        assert_eq!(
            s.get(h).unwrap().sound_negotiations,
            [Wave48SoundNegotiation {
                track_id: 7,
                sample_rate_hz: 8000,
                channels: 1,
                max_decoded_bytes: 16,
                flags: 0,
            }]
        );
        // Recorded at open, before any frame is inspected, and identical
        // to the AudioTrackInfo negotiation for the same track.
        let info = audio_track_info(s.get(h).unwrap(), 7).unwrap();
        let n = s.get(h).unwrap().sound_negotiations[0];
        assert_eq!(
            info,
            [
                u64::from(n.track_id),
                n.sample_rate_hz,
                n.channels,
                n.max_decoded_bytes,
                n.flags
            ]
        );
        // Stereo + DCT flags (0x3000) negotiate as two channels, flags raw.
        let mut bytes = wave38_audio_fixture();
        bytes[50..52].copy_from_slice(&0x3000u16.to_le_bytes());
        let h2 = s.open(&bytes, 0).unwrap();
        let n2 = s.get(h2).unwrap().sound_negotiations[0];
        assert_eq!(n2.channels, 2);
        assert_eq!(n2.flags, 0x3000);
        // Every parsed track of any movie is negotiated exactly once.
        let h3 = s.open(&fixture(), 0).unwrap();
        let negotiations = s.get(h3).unwrap().sound_negotiations.clone();
        assert_eq!(negotiations.len(), s.get(h3).unwrap().movie.tracks.len());
        for n in negotiations {
            let info = audio_track_info(s.get(h3).unwrap(), u64::from(n.track_id)).unwrap();
            assert_eq!(
                info,
                [
                    u64::from(n.track_id),
                    n.sample_rate_hz,
                    n.channels,
                    n.max_decoded_bytes,
                    n.flags
                ]
            );
        }
    }

    #[test]
    fn wave48_sound_registration_classifies_first_arg() {
        use crate::memory::MemoryPermissions;
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        // Data-shaped first argument: leading qwords are read verbatim and
        // the pointer is not executable.
        for (i, v) in [0x1111u64, 0x2222, 0x3333, 0x4444].into_iter().enumerate() {
            m.write_u64(0x10000 + i as u64 * 8, v).unwrap();
        }
        let reg = wave48_parse_sound_registration(&m, 0x10000, 0);
        assert_eq!(reg.first_arg, 0x10000);
        assert_eq!(reg.second_arg, 0);
        assert!(!reg.first_arg_is_code);
        assert_eq!(reg.leading_qwords, [0x1111, 0x2222, 0x3333, 0x4444]);
        assert_eq!(reg.leading_qwords_read, 4);
        // Code-shaped first argument: consistent with the (open fn, param)
        // registration shape in public Bink headers; second arg verbatim.
        m.write_u64(0x20000, 0xdead_beef).unwrap();
        let reg = wave48_parse_sound_registration(&m, 0x20000, 7);
        assert!(reg.first_arg_is_code);
        assert_eq!(reg.leading_qwords[0], 0xdead_beef);
        assert_eq!(reg.second_arg, 7);
        // Null (sound system cleared) and unmapped first arguments are
        // valid registrations to record verbatim, never errors: the
        // oracle forwards a null open unchanged, and a function pointer
        // must not be harvested as a data struct. The diagnostic peek
        // simply reads nothing for them.
        let reg = wave48_parse_sound_registration(&m, 0, 0);
        assert_eq!(reg.first_arg, 0);
        assert!(!reg.first_arg_is_code);
        assert_eq!(reg.leading_qwords_read, 0);
        let reg = wave48_parse_sound_registration(&m, 0x90000, 0);
        assert_eq!(reg.first_arg, 0x90000);
        assert!(!reg.first_arg_is_code);
        assert_eq!(reg.leading_qwords_read, 0);
    }

    #[test]
    fn wave48_free_globals_clears_sound_registration() {
        let mut s = State::default();
        s.wave48_sound = Some(Wave48SoundRegistration {
            first_arg: 0x10000,
            second_arg: 0,
            first_arg_is_code: true,
            leading_qwords: [0; 4],
            leading_qwords_read: 1,
        });
        let a = Win64Args {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        let mut m = GuestMemory::new();
        assert_eq!(dispatch("FreeGlobals", &mut s, &a, &mut m, 0), Ok(()));
        assert_eq!(s.wave48_sound, None);
    }

    #[test]
    fn wave37_keys() {
        let movie = Movie::parse(&fixture()).unwrap();
        assert_eq!(wave37_key(&movie, 2, 0), Ok(1));
        assert_eq!(wave37_key(&movie, 2, 1), Ok(3));
        assert_eq!(wave37_key(&movie, 2, 2), Ok(1));
        assert_eq!(wave37_key(&movie, 1, 129), Ok(3));
        assert_eq!(wave37_key(&movie, 3, 129), Ok(0));
        assert_eq!(wave37_key(&movie, 0, 0), Err(INVALID));
        assert_eq!(wave37_key(&movie, 1, 3), Err(INVALID));
    }
    #[test]
    fn wave37_controls() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        assert_eq!(wave37_control(&mut s, "BinkWait", h, 0, 0, 0), Ok(0));
        assert_eq!(wave37_control(&mut s, "BinkPause", h, 1, 0, 10), Ok(0));
        assert_eq!(wave37_control(&mut s, "BinkWait", h, 0, 0, 20), Ok(1));
        assert_eq!(wave37_control(&mut s, "BinkPause", h, 0, 0, 30), Ok(1));
        assert_eq!(
            wave37_control(&mut s, "BinkNextFrame", h, 0, 0, 30),
            Err(EMPTY)
        );
        s.get(h).unwrap().inspect().unwrap();
        assert_eq!(wave37_control(&mut s, "BinkNextFrame", h, 0, 0, 30), Ok(0));
        assert_eq!(s.get(h).unwrap().cursor.position(), 1);
        assert_eq!(wave37_control(&mut s, "BinkWait", h, 0, 0, 30), Ok(1));
        assert_eq!(
            wave37_control(&mut s, "BinkShouldSkip", h, 0, 0, 900000),
            Ok(1)
        );
    }
    #[test]
    fn wave37_close_and_loop() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        assert_eq!(wave37_control(&mut s, "BinkSetWillLoop", h, 1, 0, 0), Ok(0));
        let p = s.get(h).unwrap();
        p.seek(2, 0).unwrap();
        p.inspect().unwrap();
        assert_eq!(wave37_control(&mut s, "BinkNextFrame", h, 0, 0, 0), Ok(0));
        assert_eq!(s.get(h).unwrap().cursor.position(), 0);
        assert_eq!(wave37_control(&mut s, "BinkClose", h, 0, 0, 0), Ok(0));
        assert_eq!(
            wave37_control(&mut s, "BinkClose", h, 0, 0, 0),
            Err(INVALID)
        );
    }
    #[test]
    fn wave37_busy_and_invalid() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.submit(h, &[1], 0).unwrap();
        assert_eq!(wave37_control(&mut s, "BinkClose", h, 0, 0, 0), Err(BUSY));
        assert_eq!(wave37_control(&mut s, "BinkPause", h, 1, 0, 0), Err(BUSY));
        assert_eq!(
            wave37_control(&mut s, "BinkNextFrame", h, 0, 0, 0),
            Err(BUSY)
        );
        assert_eq!(wave37_control(&mut s, "BinkWait", 0, 0, 0, 0), Err(INVALID));
    }
    fn fixture() -> Vec<u8> {
        let mut b = vec![0; 72];
        b[..4].copy_from_slice(b"KB2f");
        for (p, v) in [
            (4, 64u32),
            (8, 3),
            (12, 4),
            (16, 3),
            (20, 16),
            (24, 16),
            (28, 25),
            (32, 1),
            (44, 61),
            (48, 64),
            (52, 69),
            (56, 72),
        ] {
            b[p..p + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[60..72].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        b
    }
    #[test]
    fn wave28_open_close() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        assert_eq!(s.total, 72);
        s.close(h).unwrap();
        assert_eq!(s.total, 0);
        assert_eq!(s.close(h), Err(INVALID));
        assert_ne!(s.open(&fixture(), 0).unwrap(), h);
    }
    #[test]
    fn wave28_capacity() {
        let mut s = State::default();
        for _ in 0..MAX_MOVIES {
            s.open(&fixture(), 0).unwrap();
        }
        assert_eq!(s.open(&fixture(), 0), Err(OOM));
    }
    #[test]
    fn wave28_packet_progress() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        let p = s.get(h).unwrap();
        assert_eq!(p.advance(0), Err(EMPTY));
        p.inspect().unwrap();
        assert!(p.advance(0).unwrap());
        assert_eq!(p.ready(), Err(EMPTY));
        p.inspect().unwrap();
        assert!(p.advance(0).unwrap());
        p.inspect().unwrap();
        assert!(!p.advance(0).unwrap());
        assert_eq!(p.inspect(), Err(EMPTY));
    }
    #[test]
    fn wave28_seek_invalidates() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        let p = s.get(h).unwrap();
        p.inspect().unwrap();
        assert_eq!(p.seek(1, 0), Ok(0));
        assert_eq!(p.ready(), Err(EMPTY));
        assert_eq!(p.cursor.position(), 1);
    }
    #[test]
    fn wave28_loop() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        let p = s.get(h).unwrap();
        p.seek(2, 0).unwrap();
        p.cursor.set_looping(true);
        p.inspect().unwrap();
        assert!(p.advance(0).unwrap());
        assert_eq!(p.cursor.position(), 0);
        assert_eq!(p.ready(), Err(EMPTY));
    }
    #[test]
    fn wave28_workers() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.submit(h, &[1], 0).unwrap();
        assert_eq!(s.close(h), Err(BUSY));
        s.stop(&[1]).unwrap();
        assert_eq!(s.join(&[1]), Err(BUSY));
        s.wait_job(h).unwrap();
        s.join(&[1]).unwrap();
        s.close(h).unwrap();
    }
    #[test]
    fn wave28_worker_busy() {
        let mut s = State::default();
        let a = s.open(&fixture(), 0).unwrap();
        let b = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.submit(a, &[1], 0).unwrap();
        assert_eq!(s.submit(b, &[1], 0), Err(BUSY));
        s.start(2).unwrap();
        s.submit(b, &[1, 2], 0).unwrap();
        s.wait_job(a).unwrap();
        s.wait_job(b).unwrap();
    }
    #[test]
    fn wave28_bad_movie() {
        let mut s = State::default();
        assert_eq!(s.open(&[0; 44], 0), Err(INVALID));
        assert_eq!(s.total, 0);
    }
    #[test]
    fn wave28_stop_transaction() {
        let mut s = State::default();
        s.start(1).unwrap();
        assert_eq!(s.stop(&[1, 2]), Err(INVALID));
        assert_eq!(s.workers.get(&1), Some(&true));
    }
    #[test]
    fn wave28_paused_submit() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(1).unwrap();
        s.get(h).unwrap().cursor.pause(0).unwrap();
        assert_eq!(s.submit(h, &[1], 0), Err(BUSY));
    }
    #[test]
    fn wave48_prefix_and_sync() {
        use crate::memory::MemoryPermissions;
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut s = State::default();
        let flags = W48_WILL_LOOP | 0x2000;
        let h = 0x10000u64;
        assert_eq!(s.open_at(&fixture(), 0, h, flags, true), Ok(h));
        let p = s.get(h).unwrap();
        assert_eq!(p.hbink, Some(h));
        assert_eq!(wave48_prefix(p), [16, 16, 3, 1, 0, 25, 1, 0, flags]);
        wave48_sync_handle(&s, h, &mut m).unwrap();
        assert_eq!(m.read_u32(0x10000).unwrap(), 16);
        assert_eq!(m.read_u32(0x10000 + 32).unwrap(), flags);
        let p = s.get(h).unwrap();
        p.inspect().unwrap();
        assert!(p.advance(0).unwrap());
        p.inspect().unwrap();
        assert_eq!(p.seek(2, 0), Ok(2));
        p.inspect().unwrap();
        // Looping was taken from the open flags: advancing past the
        // last frame wraps the 1-based frame number back to 1.
        assert!(p.advance(0).unwrap());
        wave48_sync_handle(&s, h, &mut m).unwrap();
        assert_eq!(m.read_u32(0x10000 + 12).unwrap(), 1);
        assert_eq!(m.read_u32(0x10000 + 16).unwrap(), 3);
        assert_eq!(wave37_control(&mut s, "BinkSetWillLoop", h, 0, 0, 0), Ok(0));
        wave48_sync_handle(&s, h, &mut m).unwrap();
        assert_eq!(m.read_u32(0x10000 + 32).unwrap(), 0x2000);
    }
    #[test]
    fn wave48_names() {
        use crate::memory::MemoryPermissions;
        assert_eq!(
            wave48_ansi_name(b"Movies\\Intro.BIK\0junk"),
            Some("movies\\intro.bik".to_owned())
        );
        assert_eq!(
            wave48_ansi_name(b"C:\\Media\\A.BIK\0"),
            Some("media\\a.bik".to_owned())
        );
        // Any drive letter and the package schemes name the volume
        // root the bare drive keys are admitted under, not a path
        // component: a `G:`- or `platform:`-spelled movie name must
        // resolve to the same key as its rooted spelling.
        for name in [
            &b"G:\\Movies\\Intro.BIK\0"[..],
            &b"platform:/Movies/Intro.BIK\0"[..],
            &b"xg:/Movies/Intro.BIK\0"[..],
            &b"\\Movies\\Intro.BIK\0"[..],
        ] {
            assert_eq!(
                wave48_ansi_name(name),
                Some("movies\\intro.bik".to_owned()),
                "name: {name:?}"
            );
        }
        assert_eq!(
            wave48_ansi_name(b"g:intro.bik\0"),
            Some("intro.bik".to_owned())
        );
        assert_eq!(
            wave48_ansi_name(b"a\\..\\b.bik\0"),
            Some("b.bik".to_owned())
        );
        assert_eq!(wave48_ansi_name(b"\0"), None);
        assert_eq!(wave48_ansi_name(b"no-nul"), None);
        assert_eq!(wave48_ansi_name(&[0xff, 0]), None);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, b"Media\\Intro.BIK\0").unwrap();
        assert_eq!(
            wave48_read_name(&m, 0x10000),
            Some("media\\intro.bik".to_owned())
        );
        assert_eq!(wave48_read_name(&m, 0), None);
        m.write_bytes(0x10100, &vec![b'a'; 260]).unwrap();
        assert_eq!(wave48_read_name(&m, 0x10100), None);
    }
    #[test]
    fn wave48_open_at_rejects() {
        let mut s = State::default();
        assert_eq!(s.open_at(&fixture(), 0, 0, 0, true), Err(INVALID));
        assert_eq!(s.open_at(&[0; 44], 0, 0x10000, 0, true), Err(INVALID));
        assert_eq!(s.total, 0);
        assert_eq!(s.open_at(&fixture(), 0, 0x10000, 0, true), Ok(0x10000));
        assert_eq!(s.open_at(&fixture(), 0, 0x10000, 0, true), Err(INVALID));
        assert_eq!(s.total, 72);
    }
    fn native_args() -> Win64Args {
        Win64Args {
            rcx: 0x10000,
            rdx: 0,
            r8: FROM_MEMORY as u64,
            r9: 0,
            rsp: 0,
        }
    }

    #[test]
    fn vendor_imports_ignore_unused_frame_register_and_store_callbacks() {
        use crate::import_table::ImportName;
        let mut registry = ImportRegistry::new();
        let runtime = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let shared = Arc::new(Mutex::new(State::default()));
        wave47_register(&mut registry, &runtime, &shared);
        wave48_register(&mut registry, &runtime, &shared);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &fixture()).unwrap();
        let call = |name: &str, a: Win64Args, m: &mut GuestMemory| {
            let service = registry
                .resolve(WAVE37_DLL, &ImportName::Name(name.to_owned()))
                .unwrap();
            (service.handler)(&a, &mut crate::cpu::CpuState::default(), m).unwrap()
        };
        call("BinkSetOSFileCallbacks", native_args(), &mut m);
        assert_eq!(shared.lock().unwrap().os_file_callbacks, Some(0x10000));
        let h = call("BinkOpenWithOptions", native_args(), &mut m);
        assert_ne!(h, 0);
        for r8 in [0, W47_FRAME, u64::MAX] {
            let args = Win64Args {
                rcx: h,
                rdx: 0x10200,
                r8,
                ..native_args()
            };
            call("BinkGetFrameBuffersInfo", args, &mut m);
            assert_eq!(m.read_u32(0x10200).unwrap(), 3);
            assert_eq!(m.read_u32(0x10204).unwrap(), 16);
        }
        // Native register is void-returning: the info-written descriptor
        // has pitch 0 < width, so it is rejected but must return normally
        // (0) rather than trap 0xFE, and registers no planes.
        let registered = call(
            "BinkRegisterFrameBuffers",
            Win64Args {
                rcx: h,
                rdx: 0x10200,
                r8: 0,
                ..native_args()
            },
            &mut m,
        );
        assert_eq!(registered, 0);
        assert!(
            shared.lock().unwrap().movies[&h]
                .registered_planes
                .is_empty()
        );
        call(
            "BinkSetOSFileCallbacks",
            Win64Args {
                rcx: 0,
                ..native_args()
            },
            &mut m,
        );
        assert_eq!(shared.lock().unwrap().os_file_callbacks, None);
    }

    #[test]
    fn vendor_memory_open_and_options() {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut s = State::default();
        m.write_bytes(0x10000, &fixture()).unwrap();
        let mut a = native_args();
        a.rdx = 0x04000080;
        let h = native_open(&mut s, &mut m, &a, false, 0, |_| panic!()).unwrap();
        assert_eq!(m.read_u32(h + 32).unwrap(), 0x04000080);
        assert_eq!(m.read_u32(h + 12).unwrap(), 1);
        assert_eq!(wave37_control(&mut s, "BinkGetKeyFrame", h, 2, 1, 0), Ok(3));
        assert_eq!(wave37_control(&mut s, "BinkPause", h, 1, 0, 0), Ok(0));
        wave48_rollback(&mut s, &mut m, h);
        a.rcx -= 8;
        a.rdx = 0x10200;
        a.r8 = 0x04001020;
        m.write_u64(a.rdx, 8).unwrap();
        m.write_u32(a.rdx + 8, 30000).unwrap();
        m.write_u32(a.rdx + 12, 1001).unwrap();
        let h = native_open(&mut s, &mut m, &a, true, 0, |_| panic!()).unwrap();
        assert_eq!(m.read_u32(h + 20).unwrap(), 30000);
        assert_eq!(m.read_u32(h + 24).unwrap(), 1001);
        assert_eq!(s.total, 72);
        assert_eq!(s.get(h).unwrap().packet, None);
    }

    #[test]
    fn vendor_open_rejects_invalid_lengths_and_options() {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut s = State::default();
        let a = native_args();
        m.write_bytes(a.rcx, &fixture()).unwrap();
        for size in [0, 4096, u32::MAX] {
            m.write_u32(a.rcx + 4, size).unwrap();
            assert_eq!(
                native_open(&mut s, &mut m, &a, true, 0, |_| panic!()),
                Err(INVALID)
            );
        }
        assert!(s.movies.is_empty());
        assert_eq!(s.total, 0);
        assert!(open_options(&m, 0x10ff8, 0x1000).is_err());
        assert!(open_options(&m, 0x10200, 0x1000).is_err());
        m.write_u32(0x10218, 33).unwrap();
        assert!(open_options(&m, 0x10200, 0x4000).is_err());
        assert!(open_options(&m, 0, 0x02000000).is_err());
    }

    #[test]
    fn vendor_frames_round_trip_and_atomic_rejection() {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut s = State::default();
        let a = native_args();
        m.write_bytes(a.rcx, &fixture()).unwrap();
        let h = native_open(&mut s, &mut m, &a, true, 0, |_| panic!()).unwrap();
        let p = s.get(h).unwrap();
        let d = 0x10100;
        m.write_bytes(d, &[0xaa; 265]).unwrap();
        vendor_frames(p, &mut m, d, true).unwrap();
        assert_eq!(m.read_u8(d + 264).unwrap(), 0xaa);
        for (i, v) in [3, 16, 16, 8, 8, 0].into_iter().enumerate() {
            assert_eq!(m.read_u32(d + i as u64 * 4).unwrap(), v);
        }
        for set in 0..3 {
            for plane in 0..5 {
                let record = d + 24 + 80 * set + 16 * plane;
                assert_eq!(m.read_u32(record + 8).unwrap(), u32::from(plane < 3));
                assert_eq!(m.read_u64(record).unwrap(), 0);
                if plane < 3 {
                    m.write_u64(record, 0x10400 + set * 768 + plane * 256)
                        .unwrap();
                    m.write_u32(record + 12, if plane == 0 { 16 } else { 8 })
                        .unwrap();
                }
            }
        }
        vendor_frames(p, &mut m, d, false).unwrap();
        let old = p.registered_planes.clone();
        assert_eq!(old[2][2].unwrap().span, 64);
        assert_eq!(old[0][0].unwrap().span, 256);
        assert_eq!(old[0][3], None);
        m.write_u32(d + 228, 7).unwrap();
        assert_eq!(vendor_frames(p, &mut m, d, false), Err(SMALL));
        m.write_u32(d + 228, 8).unwrap();
        m.write_u64(d + 216, 0x10ff0).unwrap();
        assert_eq!(vendor_frames(p, &mut m, d, false), Err(INVALID));
        m.write_u32(d + 20, 3).unwrap();
        assert_eq!(vendor_frames(p, &mut m, d, false), Err(INVALID));
        assert_eq!(p.registered_planes, old);
        assert_eq!(vendor_frames(p, &mut m, 0x10f00, true), Err(INVALID));
    }

    #[test]
    fn vendor_platform_unknown_preserves_output() {
        let mut m = GuestMemory::new();
        let mut s = State::default();
        let a = Win64Args {
            rcx: 7,
            rdx: 0x10000,
            ..native_args()
        };
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(a.rdx, u64::MAX).unwrap();
        assert_eq!(
            wave46_dispatch("BinkGetPlatformInfo", &mut s, &a, &mut m, 0),
            Ok(0)
        );
        assert_eq!(s.platform_query, Some((7, a.rdx)));
        assert_eq!(m.read_u64(a.rdx).unwrap(), u64::MAX);
    }

    #[test]
    fn wave48_async_singular() {
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        s.start(3).unwrap();
        let mut m = GuestMemory::new();
        let a = Win64Args {
            rcx: h,
            rdx: 3,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsync", &mut s, &a, &mut m, 0),
            Ok(1)
        );
        assert!(s.get(h).unwrap().job.is_some());
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsync", &mut s, &a, &mut m, 0),
            Err(BUSY)
        );
        s.wait_job(h).unwrap();
        let bad = Win64Args {
            rcx: h,
            rdx: u64::MAX,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsync", &mut s, &bad, &mut m, 0),
            Err(INVALID)
        );
    }

    #[test]
    fn native_async_adopts_thread_ids_started_outside_synthetic_surface() {
        use crate::memory::MemoryPermissions;
        let mut s = State::default();
        let h = s.open(&fixture(), 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Native sequence: the guest started ids 5 and 7 through
        // `BinkStartAsyncThread` (the bink_workers pool) and never
        // called the synthetic `StartWorker`, so this playback state's
        // worker map is empty. The async submit must still start.
        m.write_u32(0x20000, 5).unwrap();
        m.write_u32(0x20004, 7).unwrap();
        let a = Win64Args {
            rcx: h,
            rdx: 0x20000,
            r8: 2,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsyncMulti", &mut s, &a, &mut m, 0),
            Ok(1)
        );
        assert!(s.get(h).unwrap().job.is_some());
        assert_eq!(s.workers.get(&5), Some(&true));
        assert_eq!(s.workers.get(&7), Some(&true));
        s.wait_job(h).unwrap();
        // The singular native form adopts its id the same way.
        let b = Win64Args {
            rcx: h,
            rdx: 9,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsync", &mut s, &b, &mut m, 0),
            Ok(1)
        );
        assert_eq!(s.workers.get(&9), Some(&true));
        s.wait_job(h).unwrap();
        // Synthetic strictness is unchanged: `SubmitPacketJob` still
        // requires an explicit `StartWorker` for a fresh id.
        m.write_u32(0x20008, 11).unwrap();
        let c = Win64Args {
            rcx: h,
            rdx: 0x20008,
            r8: 1,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            dispatch("SubmitPacketJob", &mut s, &c, &mut m, 0),
            Err(INVALID)
        );
        // An id the synthetic surface stop-requested is not adopted
        // onto the native path either.
        s.start(3).unwrap();
        s.stop(&[3]).unwrap();
        let d = Win64Args {
            rcx: h,
            rdx: 3,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(
            wave46_dispatch("BinkDoFrameAsync", &mut s, &d, &mut m, 0),
            Err(INVALID)
        );
    }

    #[test]
    fn plain_open_setter_flags_use_fixture_defaults() {
        use crate::memory::MemoryPermissions;
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &fixture()).unwrap();
        let mut s = State::default();
        // Plain BinkOpen (no options struct) carrying the setter-backed
        // bits BINKFILEOFFSET | BINKFRAMERATE | BINKSNDTRACK plus
        // BINKWILLLOOP and BINKFROMMEMORY: no setter was ever called, so
        // the unset defaults apply (offset 0, container rate) and the
        // open succeeds; WILL_LOOP still lands in the prefix flags.
        let mut a = native_args();
        a.rdx = (FROM_MEMORY | 0x20 | 0x1000 | 0x4000 | W48_WILL_LOOP) as u64;
        let h = native_open(&mut s, &mut m, &a, false, 0, |_| panic!()).unwrap();
        assert_eq!(
            m.read_u32(h + 32).unwrap(),
            FROM_MEMORY | 0x20 | 0x1000 | 0x4000 | W48_WILL_LOOP
        );
        // Container rate untouched (25/1 in the fixture header).
        assert_eq!(m.read_u32(h + 20).unwrap(), 25);
        assert_eq!(m.read_u32(h + 24).unwrap(), 1);
        let p = s.get(h).unwrap();
        assert_eq!(
            p.open_flags,
            FROM_MEMORY | 0x20 | 0x1000 | 0x4000 | W48_WILL_LOOP
        );
        assert_eq!(p.movie.fps_num, 25);
        // Loop behaviour was taken from the same flag word.
        p.seek(2, 0).unwrap();
        p.inspect().unwrap();
        assert!(p.advance(0).unwrap());
        assert_eq!(s.get(h).unwrap().cursor.position(), 0);
        // BinkOpenWithOptions with a null struct plus a setter-backed
        // bit still fails closed rather than inventing an options read.
        let mut b = native_args();
        b.rdx = 0;
        b.r8 = 0x20;
        assert_eq!(
            native_open(&mut s, &mut m, &b, true, 0, |_| panic!()),
            Err(INVALID)
        );
        // And a name-based plain open with the setter bits reads the
        // fixture bytes at offset 0 through the file callback.
        let mut s2 = State::default();
        let mut c = native_args();
        m.write_bytes(0x10100, b"movie.bik\0").unwrap();
        c.rcx = 0x10100;
        c.rdx = 0x20 | 0x1000 | W48_WILL_LOOP as u64;
        let h2 = native_open(&mut s2, &mut m, &c, false, 0, |name| {
            assert_eq!(name, "movie.bik");
            Some(fixture())
        })
        .unwrap();
        assert_eq!(s2.get(h2).unwrap().movie.frame_count(), 3);
    }

    #[test]
    fn noskip_open_flag_suppresses_should_skip() {
        use crate::memory::MemoryPermissions;
        let mut s = State::default();
        let h = s
            .open_at(&fixture(), 0, 0x10000, W48_NO_SKIP, true)
            .unwrap();
        // Late enough that an ordinary movie reports skip (see
        // wave37_controls); BINKNOSKIP suppresses it on both the
        // native-name and synthetic dispatch paths.
        assert_eq!(
            wave37_control(&mut s, "BinkShouldSkip", h, 0, 0, 900_000),
            Ok(0)
        );
        let mut m = GuestMemory::new();
        m.map_region(0x20000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let a = Win64Args {
            rcx: h,
            rdx: 0x20000,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert_eq!(dispatch("ShouldSkip", &mut s, &a, &mut m, 900_000), Ok(()));
        assert_eq!(m.read_u64(0x20000).unwrap(), 0);
        // Control: the same movie without the flag still skips.
        let h2 = s.open_at(&fixture(), 0, 0x11000, 0, true).unwrap();
        assert_eq!(
            wave37_control(&mut s, "BinkShouldSkip", h2, 0, 0, 900_000),
            Ok(1)
        );
        // Clearing nothing else: BinkWait is unaffected by NOSKIP.
        assert_eq!(wave37_control(&mut s, "BinkWait", h, 0, 0, 900_000), Ok(0));
    }

    #[test]
    fn image_provider_selection_skips_native_bink_registrations() {
        use crate::import_table::ImportName;
        let mut registry = ImportRegistry::with_image_providers(&[WAVE37_DLL]).unwrap();
        let runtime = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        register(&mut registry, &runtime);
        for name in [
            "BinkOpen",
            "BinkOpenWithOptions",
            "BinkClose",
            "BinkSetOSFileCallbacks",
            "BinkSetSoundSystem",
            "BinkGetFrameBuffersInfo",
            "BinkDoFrame",
            "BinkGoto",
            "BinkSetVolume",
            "BinkPause",
        ] {
            assert!(
                registry
                    .resolve(WAVE37_DLL, &ImportName::Name(name.to_owned()))
                    .is_none(),
                "{name} must not be claimed by the fixture under an image provider"
            );
        }
        // The synthetic fixture module is a different name and stays.
        assert!(
            registry
                .resolve(DLL, &ImportName::Name("OpenMemory".to_owned()))
                .is_some()
        );
    }

    #[test]
    fn bink_open_fixture_log_line_reports_both_counter_paths() {
        assert_eq!(
            bink_open_fixture_log_line(1, 0),
            "[bink-open] path=fixture bink_open_calls=1 bink_real_open_hits=0"
        );
        assert_eq!(
            bink_open_fixture_log_line(7, 3),
            "[bink-open] path=fixture bink_open_calls=7 bink_real_open_hits=3"
        );
    }
}
