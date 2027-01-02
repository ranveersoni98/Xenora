// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous XApu results with packed, little-endian guest records.
//! PCM conversion (kind 3) is implemented; the Opus kinds (1 and 2) are
//! refused with `UNSUPPORTED` in their result records, never silenced.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const DLL: &str = "xapu.dll";
use super::{ServicesState, events};
const INVALID: u64 = 0x80070057;
const FULL: u64 = 0x8ac81000;
const BAD_COMMAND: u64 = 0x8ac81002;
const BAD_STREAM: u64 = 0x8ac81003;
const ACTIVE: u64 = 0x8ac81005;
const BAD_PACKET: u64 = 0x8ac81008;
const OOM: u64 = 0x8007000e;
const EMPTY: u64 = 0x8ac81001;
const UNSUPPORTED: u64 = 0x80004001;
const MAX_CONNECTIONS: usize = 8;
const MAX_MEMORY: usize = 64 * 1024 * 1024;
const RESULT_BYTES: usize = 80;
type R<T> = Result<T, u64>;

fn word(b: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(b[offset..offset + 4].try_into().unwrap())
}
fn span(m: &GuestMemory, p: u64, n: usize, access: &'static str) -> R<()> {
    if p == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, access).map_err(|_| INVALID)
}
fn read<const N: usize>(m: &GuestMemory, p: u64) -> R<[u8; N]> {
    span(m, p, N, "read")?;
    let mut b = [0; N];
    m.read_bytes(p, &mut b).map_err(|_| INVALID)?;
    Ok(b)
}
fn disjoint(a: u64, an: u64, b: u64, bn: u64) -> bool {
    match (a.checked_add(an), b.checked_add(bn)) {
        (Some(ae), Some(be)) => ae <= b || be <= a,
        _ => false,
    }
}
#[derive(Debug, PartialEq, Eq)]

struct Config {
    process: u32,
    streams: u32,
    capacity: u32,
    bytes: usize,
    chunk: usize,
    options: u32,
}
fn config(b: &[u8; 24]) -> R<Config> {
    let cfg = Config {
        process: word(b, 0),
        streams: word(b, 4),
        capacity: word(b, 8),
        bytes: word(b, 12) as usize,
        chunk: word(b, 16) as usize,
        options: word(b, 20),
    };
    if !(1..=500).contains(&cfg.streams)
        || !(1..=16).contains(&cfg.capacity)
        || !(1..=MAX_MEMORY).contains(&cfg.bytes)
    {
        return Err(INVALID);
    }
    match (cfg.process, cfg.chunk) {
        (1, 0) | (2 | 3, 256 | 480 | 512 | 960 | 1024) => Ok(cfg),
        (1..=3, _) => Err(INVALID),
        _ => Err(UNSUPPORTED),
    }
}
type Record = [u8; RESULT_BYTES];
fn put(r: &mut Record, offset: usize, v: u32) {
    r[offset..offset + 4].copy_from_slice(&v.to_le_bytes());
}
fn address(b: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(b[offset..offset + 8].try_into().unwrap())
}

struct Stream {
    channels: usize,
    start: f32,
    pitch: f32,
    phase: f64,
    input: Vec<f32>,
    ready: VecDeque<f32>,
}
impl Stream {
    fn new(channels: usize, pitch: f32) -> Self {
        let start = if pitch.is_finite() {
            pitch.clamp(0.125, 8.)
        } else {
            1.
        };
        Self {
            channels,
            start,
            pitch: start,
            phase: 0.,
            input: vec![],
            ready: VecDeque::new(),
        }
    }
    fn convert(&mut self, target: f32, ramp: f32) -> usize {
        let target = if target.is_finite() {
            target.clamp(0.125, 8.)
        } else {
            self.pitch
        };
        let step = ramp.abs();
        let n = self.channels;
        let frames = self.input.len() / n;
        while self.phase.floor() as usize + 1 < frames {
            let i = self.phase as usize * n;
            let t = self.phase.fract() as f32;
            for j in i..i + n {
                let v = self.input[j];
                self.ready.push_back(v + (self.input[j + n] - v) * t);
            }
            self.phase += self.pitch as f64;
            self.pitch = if step > 0. {
                self.pitch + (target - self.pitch).clamp(-step, step)
            } else {
                target
            };
        }
        let used = (self.phase as usize).min(frames);
        self.input.drain(..used * n);
        self.phase -= used as f64;
        used
    }
    fn process(
        &mut self,
        cfg: &Config,
        b: &[u8; 64],
        r: &mut Record,
        m: &mut GuestMemory,
    ) -> R<()> {
        let n = self.channels;
        let len = word(b, 40) as usize;
        let src = address(b, 44);
        let room = word(b, 52) as usize / 4;
        let dst = address(b, 56);
        r[56..64].copy_from_slice(&b[56..64]);
        r[68..80].copy_from_slice(&b[40..52]);
        if dst == 0 || (cfg.process == 1 && len == 0) {
            return Err(INVALID);
        }
        if len > 0 {
            span(m, src, len, "read")?;
        }
        let frames = if cfg.process == 3 {
            len / (4 * n)
        } else {
            // Opus kinds (1 decode, 2 decode+convert) lack a verified
            // packet-window mapping. Refuse them in the result record instead of
            // substituting silence for the requested packet window and
            // reporting success: emitted silence is indistinguishable
            // from a working decode to the guest, so the failure must be
            // visible. (Decode with no packet was rejected above.)
            let first = word(b, 32) as usize;
            if first > 5760 {
                return Err(BAD_PACKET);
            }
            return Err(UNSUPPORTED);
        };
        let planar = n == 2 && cfg.options & 4 != 0;
        let chunk = cfg.chunk;
        let limit = if planar {
            room.saturating_sub(chunk)
        } else {
            room / n
        }
        .min(chunk);
        if limit > 0 {
            span(
                m,
                dst,
                4 * if planar { chunk + limit } else { limit * n },
                "write",
            )?;
        }
        // Bound retained samples even when callers repeatedly provide no output room.
        if frames > 65536 || self.ready.len() + 8 * (self.input.len() + frames * n) > 1_048_576 {
            return Err(OOM);
        }
        if cfg.process == 3 {
            let mut bytes = vec![0; frames * n * 4];
            if frames != 0 {
                m.read_bytes(src, &mut bytes).map_err(|_| INVALID)?;
            }
            for i in 0..frames * n {
                let index = if n == 2 && cfg.options & 2 != 0 {
                    i / 2 + (i % 2) * frames
                } else {
                    i
                };
                self.input.push(f32::from_bits(word(&bytes, index * 4)));
            }
        }
        let used = self.convert(f32::from_bits(word(b, 28)), f32::from_bits(word(b, 24)));
        let available = self.ready.len() / n;
        let give = if available >= chunk || word(b, 12) & 2 != 0 {
            available.min(limit)
        } else {
            0
        };
        let mut bytes = Vec::with_capacity(give * n * 4);
        for i in 0..give * n {
            let index = if planar { (i % give) * 2 + i / give } else { i };
            bytes.extend_from_slice(&self.ready[index].to_le_bytes());
        }
        let size = if give == 0 {
            0
        } else if planar {
            m.write_bytes(dst, &bytes[..give * 4])
                .map_err(|_| INVALID)?;
            m.write_bytes(dst + chunk as u64 * 4, &bytes[give * 4..])
                .map_err(|_| INVALID)?;
            (chunk + give) * 4
        } else {
            m.write_bytes(dst, &bytes).map_err(|_| INVALID)?;
            bytes.len()
        };
        self.ready.drain(..give * n);
        let left = available - give;
        put(
            r,
            24,
            u32::from(give > 0) | if left >= chunk { 4 } else { 2 },
        );
        let data = left.min(65535) as u64
            | ((used.min(65535) as u64) << 16)
            | (((self.input.len() / n).min(65535) as u64) << 48);
        r[28..36].copy_from_slice(&data.to_le_bytes());
        put(r, 48, give as u32);
        put(r, 52, size as u32);
        put(r, 64, self.pitch.to_bits());
        Ok(())
    }
}
struct Connection {
    cfg: Config,
    memory: u64,
    event: u64,
    active: BTreeMap<u32, Stream>,
    queued: Vec<u32>,
    results: VecDeque<Record>,
    accepted: u32,
    dequeued: u32,
}
impl Connection {
    fn enqueue(&mut self, m: &mut GuestMemory, p: u64) -> R<bool> {
        let id = read::<24>(m, p)?;
        let stream = word(&id, 4);
        let options = word(&id, 12);
        let pending = self.queued.get_mut(stream as usize).ok_or(BAD_STREAM)?;
        if *pending >= self.cfg.capacity {
            return Err(FULL);
        }
        let mut r = [0; 80];
        r[..24].copy_from_slice(&id);
        put(&mut r, 64, 1f32.to_bits());
        let status = match word(&id, 0) {
            1 => {
                let b = read::<56>(m, p)?;
                let channels = word(&b, 24) as usize;
                use std::collections::btree_map::Entry;
                match self.active.entry(stream) {
                    Entry::Occupied(_) => Err(ACTIVE),
                    Entry::Vacant(_) if !(1..=2).contains(&channels) => Err(INVALID),
                    Entry::Vacant(slot) => {
                        slot.insert(Stream::new(channels, f32::from_bits(word(&b, 40))));
                        Ok(())
                    }
                }
            }
            2 => {
                self.active.remove(&stream);
                Ok(())
            }
            3 => {
                let cmd = read::<64>(m, p)?;
                if let Some(s) = self.active.get_mut(&stream) {
                    s.process(&self.cfg, &cmd, &mut r, m)
                } else {
                    Err(BAD_STREAM)
                }
            }
            4 => Ok(()),
            5 => {
                if options & 4 == 0
                    && let Some(s) = self.active.get_mut(&stream)
                {
                    *s = Stream::new(s.channels, s.start);
                }
                Ok(())
            }
            _ => return Err(BAD_COMMAND),
        };
        if let Err(e) = status {
            put(&mut r, 44, e as u32);
        }
        self.results.push_back(r);
        *pending += 1;
        self.accepted = self.accepted.wrapping_add(1);
        Ok(options & 1 != 0)
    }
}
#[derive(Default)]
struct State {
    next: u64,
    connections: BTreeMap<u64, Connection>,
}
impl State {
    fn invoke(
        &mut self,
        services: &ServicesState,
        teb: u64,
        name: &str,
        a: &Win64Args,
        m: &mut GuestMemory,
    ) -> R<u64> {
        let (x, y, z) = (a.rcx, a.rdx, a.r8);
        if name == "XApuConnect" {
            let cfg = config(&read::<24>(m, x)?)?;
            span(m, y, 16, "write")?;
            span(m, z, 8, "write")?;
            if !disjoint(x, 24, y, 16) || !disjoint(x, 24, z, 8) || !disjoint(y, 16, z, 8) {
                return Err(INVALID);
            }
            if self.connections.len() >= MAX_CONNECTIONS {
                return Err(OOM);
            }
            let next = self.next.checked_add(1).ok_or(OOM)?;
            let h = 0x5841_0000_0000u64.checked_add(next).ok_or(OOM)?;
            let memory = m
                .map_heap_allocation(PROCESS_HEAP, cfg.bytes)
                .map_err(|_| OOM)?;
            let mut out = [0; 16];
            out[..8].copy_from_slice(&memory.to_le_bytes());
            let event = if cfg.options & 8 != 0 {
                events::create_event_typed(services, teb, 0, 0, 0, 0).unwrap_or(0)
            } else {
                0
            };
            if cfg.options & 8 != 0 && event == 0 {
                m.release_heap_allocation(PROCESS_HEAP, memory);
                return Err(OOM);
            }
            out[8..].copy_from_slice(&event.to_le_bytes());
            if m.write_bytes(y, &out).is_err() || m.write_u64(z, h).is_err() {
                m.release_heap_allocation(PROCESS_HEAP, memory);
                return Err(INVALID);
            }
            self.connections.insert(
                h,
                Connection {
                    queued: vec![0; cfg.streams as usize],
                    cfg,
                    memory,
                    event,
                    active: BTreeMap::new(),
                    results: VecDeque::new(),
                    accepted: 0,
                    dequeued: 0,
                },
            );
            self.next = next;
            return Ok(0);
        }
        if name == "XApuGetResultCount" && x == 0 {
            return Ok(0);
        }
        let c = self.connections.get_mut(&x).ok_or(INVALID)?;
        if m.heap_allocation_size(PROCESS_HEAP, c.memory) != Some(c.cfg.bytes) {
            return Err(INVALID);
        }
        match name {
            "XApuEnqueueCommand" => {
                if z != 0 {
                    span(m, z, 4, "write")?;
                }
                let signal = c.enqueue(m, y)?;
                if z != 0 {
                    m.write_u32(z, c.accepted).map_err(|_| INVALID)?;
                }
                if signal && c.event != 0 {
                    events::signal_event_handle(services, c.event);
                }
                Ok(0)
            }
            "XApuGetResultCount" => {
                if y != 0 {
                    span(m, y, 4, "write")?;
                    m.write_u32(y, c.dequeued).map_err(|_| INVALID)?;
                }
                Ok(c.results.len() as u64)
            }
            "XApuDequeueResult" => {
                if y == 0 {
                    return Err(INVALID);
                }
                let result = c.results.front().ok_or(EMPTY)?;
                span(m, y, RESULT_BYTES, "write")?;
                let next = c.dequeued.wrapping_add(1);
                m.write_bytes(y, result).map_err(|_| INVALID)?;
                c.queued[word(result, 4) as usize] -= 1;
                c.results.pop_front();
                c.dequeued = next;
                Ok(0)
            }
            "XApuDisconnect" => {
                if c.event != 0 {
                    services
                        .objects
                        .lock()
                        .expect("guest objects")
                        .handles
                        .remove(&c.event);
                }
                if !m.release_heap_allocation(PROCESS_HEAP, c.memory) {
                    return Err(INVALID);
                }
                self.connections.remove(&x);
                Ok(0)
            }
            _ => Err(UNSUPPORTED),
        }
    }
}
pub(super) fn register(registry: &mut ImportRegistry, services: &Arc<ServicesState>) {
    let state = Arc::new(Mutex::new(State::default()));
    for name in [
        "XApuConnect",
        "XApuEnqueueCommand",
        "XApuGetResultCount",
        "XApuDequeueResult",
        "XApuDisconnect",
    ] {
        let shared = Arc::clone(&state);
        let services = Arc::clone(services);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, cpu, m| {
            let mut s = shared
                .lock()
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            match s.invoke(&services, cpu.gs_base, name, a, m) {
                Ok(v) => Ok(v),
                // A count cannot convey an HRESULT; halt on invalid access.
                Err(_) if name == "XApuGetResultCount" => Err(ExitReason::IllegalInstruction(0xfe)),
                Err(e) => Ok(e),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_pitch_interpolates_across_packet_boundary() {
        let mut s = Stream::new(1, 0.5);
        s.input.extend([0., 2.]);
        assert_eq!(s.convert(0.5, 0.), 1);
        assert_eq!(s.input, [2.]);
        s.input.push(6.);
        assert_eq!(s.convert(0.5, 0.), 1);
        assert_eq!(s.ready, [0., 1., 2., 4.]);
    }

    #[test]
    fn packed_fifo_and_per_stream_capacity() {
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        let mut c = Connection {
            cfg: Config {
                process: 3,
                streams: 2,
                capacity: 1,
                bytes: 64,
                chunk: 256,
                options: 0,
            },
            memory: p,
            event: 0,
            active: BTreeMap::new(),
            queued: vec![0; 2],
            results: VecDeque::new(),
            accepted: 0,
            dequeued: 0,
        };
        m.write_u32(p, 4).unwrap();
        m.write_u64(p + 16, 0x1234_5678_9abc_def0).unwrap();
        assert_eq!(c.enqueue(&mut m, p), Ok(false));
        assert_eq!(c.enqueue(&mut m, p), Err(FULL));
        m.write_u32(p + 4, 1).unwrap();
        m.write_u32(p, 3).unwrap();
        assert_eq!(c.enqueue(&mut m, p), Ok(false));
        assert_eq!(c.accepted, 2);
        assert_eq!(address(&c.results[0], 16), 0x1234_5678_9abc_def0);
        assert_eq!(word(&c.results[0], 0), 4);
        assert_eq!(word(&c.results[1], 44), BAD_STREAM as u32);
    }

    #[test]
    fn opus_kinds_are_refused_not_silenced() {
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let mut cmd = [0; 64];
        cmd[28..32].copy_from_slice(&1f32.to_le_bytes());
        cmd[36..40].copy_from_slice(&257u32.to_le_bytes());
        cmd[40] = 1;
        cmd[44..52].copy_from_slice(&p.to_le_bytes());
        cmd[52..56].copy_from_slice(&2048u32.to_le_bytes());
        cmd[56..64].copy_from_slice(&(p + 64).to_le_bytes());
        for process in [1, 2] {
            m.write_u32(p + 64, u32::MAX).unwrap();
            let mut r = [0; 80];
            let cfg = Config {
                process,
                streams: 1,
                capacity: 1,
                bytes: 4096,
                chunk: if process == 1 { 0 } else { 256 },
                options: 0,
            };
            // The error reaches the result record at offset 44 via
            // enqueue; the output buffer and the frame count stay untouched.
            assert_eq!(
                Stream::new(1, 1.).process(&cfg, &cmd, &mut r, &mut m),
                Err(UNSUPPORTED)
            );
            assert_eq!(word(&r, 48), 0);
            assert_eq!(m.read_u32(p + 64).unwrap(), u32::MAX);
        }
        // An out-of-range first frame is still the more specific refusal.
        cmd[32..36].copy_from_slice(&5761u32.to_le_bytes());
        let cfg = Config {
            process: 1,
            streams: 1,
            capacity: 1,
            bytes: 4096,
            chunk: 0,
            options: 0,
        };
        let mut r = [0; 80];
        assert_eq!(
            Stream::new(1, 1.).process(&cfg, &cmd, &mut r, &mut m),
            Err(BAD_PACKET)
        );
    }

    #[test]
    fn unknown_process_kind_is_unsupported_at_connect() {
        let mut b = [0u8; 24];
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[12..16].copy_from_slice(&4096u32.to_le_bytes());
        b[0..4].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(config(&b), Err(UNSUPPORTED));
        // A known kind with an unusable output chunk is invalid, not
        // unsupported, matching the connect contract.
        b[0..4].copy_from_slice(&2u32.to_le_bytes());
        b[16..20].copy_from_slice(&300u32.to_le_bytes());
        assert_eq!(config(&b), Err(INVALID));
    }
}
