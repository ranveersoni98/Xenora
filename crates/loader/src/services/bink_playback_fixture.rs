// SPDX-License-Identifier: GPL-3.0-or-later
//! Independently authored fixture ABI. All frame data is compressed, not pixels.
use super::ServicesState;
use super::bink_container::{Cursor, Mode, Movie};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, BTreeSet};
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
    check(m, p, 8, "write")?;
    m.write_u64(p, v).map_err(|_| INVALID)
}
fn out(m: &mut GuestMemory, p: u64, v: &[u64]) -> R<()> {
    check(m, p, v.len() * 8, "write")?;
    let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
    m.write_bytes(p, &b).map_err(|_| INVALID)
}
fn read(m: &GuestMemory, p: u64, len: usize) -> R<Vec<u8>> {
    check(m, p, len, "read")?;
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
    check(m, p, b.len(), "write")?;
    m.write_bytes(p, b).map_err(|_| INVALID)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Job {
    worker: u32,
    generation: u64,
    frame: usize,
}
struct Playback {
    movie: Movie,
    cursor: Cursor,
    bytes: usize,
    packet: Option<(u64, usize)>,
    job: Option<Job>,
    buffer: Option<(u64, usize)>,
    volumes: BTreeMap<u32, u32>,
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
        self.movie
            .packets(self.cursor.position())
            .map_err(|_| INVALID)?;
        self.packet = Some(self.stamp());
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
}
impl State {
    fn open(&mut self, b: &[u8], now: u64) -> R<u64> {
        if self.movies.len() >= MAX_MOVIES
            || self.total.checked_add(b.len()).ok_or(OOM)? > MAX_TOTAL
        {
            return Err(OOM);
        }
        let movie = Movie::parse(b).map_err(|_| INVALID)?;
        let next = self.next.checked_add(1).ok_or(OOM)?;
        let handle = 0x4249_0000_0000u64.checked_add(next).ok_or(OOM)?;
        self.movies.insert(
            handle,
            Playback {
                movie,
                cursor: Cursor::new(now),
                bytes: b.len(),
                packet: None,
                job: None,
                buffer: None,
                volumes: BTreeMap::new(),
            },
        );
        self.total += b.len();
        self.next = next;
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
    fn submit(&mut self, h: u64, ids: &[u32]) -> R<()> {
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
        p.job = Some(Job {
            worker,
            generation,
            frame,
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
    let b = read(m, p, n(count, MAX_WORKERS)? * 4)?;
    let values: Vec<u32> = b
        .chunks_exact(4)
        .map(|x| u32::from_le_bytes(x.try_into().unwrap()))
        .collect();
    if values.iter().copied().collect::<BTreeSet<_>>().len() != values.len() {
        return Err(INVALID);
    };
    Ok(values)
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
        "Close" => s.close(a.rcx),
        "FreeGlobals" => {
            if !s.movies.is_empty() || !s.workers.is_empty() {
                Err(BUSY)
            } else {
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
            Ok(())
        }
        "Wait" | "ShouldSkip" => {
            let p = s.get(a.rcx)?;
            let value = if name == "Wait" {
                p.cursor.due(&p.movie, now).map(|v| !v)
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
            let packets = p.movie.packets(p.cursor.position()).map_err(|_| INVALID)?;
            check(m, a.rdx, 8, "write")?;
            let end = dst.checked_add(packets.video.len() as u64).ok_or(INVALID)?;
            if a.rdx < end && dst < a.rdx + 8 {
                return Err(INVALID);
            };
            copy(m, dst, cap as u64, packets.video)?;
            put(m, a.rdx, packets.video.len() as u64)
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
        "SubmitPacketJob" => s.submit(a.rcx, &ids(m, a.rdx, a.r8)?),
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
    let previous = (0..=frame)
        .rev()
        .find(|&i| (!exclusive || i != frame) && movie.keyframe(i).unwrap_or(false));
    let next = (frame..movie.frame_count())
        .find(|&i| (!exclusive || i != frame) && movie.keyframe(i).unwrap_or(false));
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
            Ok(0)
        }
        "BinkWait" => Ok(u64::from(
            !p.cursor.due(&p.movie, now).map_err(|_| INVALID)?,
        )),
        "BinkShouldSkip" => Ok(u64::from(
            p.cursor.should_skip(&p.movie, now).map_err(|_| INVALID)?,
        )),
        _ => Err(NOT_IMPL),
    }
}
// Native-name experimental subset, restricted to fixture-issued handles.
// No decoder, audio output or native HBINK memory layout is implied.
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
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, _| {
            let mut s = shared.lock().expect("Bink fixture state");
            wave38_control(
                &mut s,
                name,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                runtime.clock.performance_count(),
            )
            .map_err(|_| crate::cpu::ExitReason::IllegalInstruction(0xfe))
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
        registry.register_with_status(WAVE37_DLL, name, ServiceStatus::Partial, move |a, _, _| {
            let mut s = shared.lock().expect("Bink fixture state");
            wave37_control(
                &mut s,
                name,
                a.rcx,
                a.rdx as u32,
                a.r8 as u32,
                runtime.clock.performance_count(),
            )
            .map_err(|_| crate::cpu::ExitReason::IllegalInstruction(0xfe))
        });
    }
}

// Wave 46: explicit packet-only fixture contracts. Native HBINK memory,
// frame buffer layouts, platform selectors and callbacks are not assumed.
const W46_OPEN_TAG: u32 = 0x5842_3436; // XB46
const W46_PLATFORM_TAG: u32 = 0x5842_5049; // XBPI
const W46_OPS: &[&str] = &[
    "BinkOpenWithOptions",
    "BinkDoFrame",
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
fn wave46_wait(s: &mut State, h: u64, timeout: i32) -> R<u64> {
    let p = s.get(h)?;
    if timeout < -1 {
        return Err(INVALID);
    }
    if p.job.is_none() {
        return Ok(u64::from(p.ready().is_ok()));
    }
    // A zero-time poll never advances the deterministic fixture job.
    if timeout == 0 {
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
        "BinkOpenWithOptions" => {
            // Explicit fixture flag distinguishes this from native file-name calls.
            if a.r8 as u32 != W46_OPEN_TAG {
                return Err(NOT_IMPL);
            }
            let len = wave46_options(m, a.rdx)?;
            let bytes = read(m, a.rcx, len)?;
            s.open(&bytes, now)
        }
        "BinkGetPlatformInfo" => {
            if a.rcx as u32 != W46_PLATFORM_TAG {
                return Err(NOT_IMPL);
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
        "BinkDoFrame" => wave46_sync(s.get(a.rcx)?),
        "BinkDoFrameAsyncMulti" => {
            let workers = ids(m, a.rdx, a.r8 as u32 as u64)?;
            s.submit(a.rcx, &workers)?;
            Ok(1)
        }
        "BinkDoFrameAsyncWait" => wave46_wait(s, a.rcx, a.rdx as u32 as i32),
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
                        "BinkOpenWithOptions"
                            | "BinkGetPlatformInfo"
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

pub(super) fn register(registry: &mut ImportRegistry, runtime: &Arc<ServicesState>) {
    let shared = Arc::new(Mutex::new(State::default()));
    wave37_register(registry, runtime, &shared);
    wave38_register(registry, runtime, &shared);
    wave46_register(registry, runtime, &shared);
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
        s.submit(h, &[1]).unwrap();
        assert_eq!(wave46_sync(s.get(h).unwrap()), Err(BUSY));
        assert_eq!(wave46_wait(&mut s, h, -2), Err(INVALID));
        assert_eq!(wave46_wait(&mut s, h, 0), Ok(0));
        assert!(s.get(h).unwrap().job.is_some());
        assert_eq!(wave46_wait(&mut s, h, -1), Ok(1));
        assert!(s.get(h).unwrap().job.is_none());
        assert_eq!(wave46_wait(&mut s, h, 0), Ok(1));
        assert_eq!(s.get(h).unwrap().advance(0), Ok(true));
        assert_eq!(wave46_wait(&mut s, h, 0), Ok(0));
        assert_eq!(wave46_wait(&mut s, 0, -1), Err(INVALID));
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
        s.submit(h, &[1]).unwrap();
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
        s.submit(h, &[1]).unwrap();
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
        s.submit(h, &[1]).unwrap();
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
        s.submit(a, &[1]).unwrap();
        assert_eq!(s.submit(b, &[1]), Err(BUSY));
        s.start(2).unwrap();
        s.submit(b, &[1, 2]).unwrap();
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
        assert_eq!(s.submit(h, &[1]), Err(BUSY));
    }
}
