// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicitly tagged synthetic XApu protocol; not Xbox ABI conformance.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

const DLL: &str = "xapu.dll";
const TAG: u32 = 0x31504158; // XAP1, fixture-only processing kind
const INVALID: u64 = 0x80070057;
const BUSY: u64 = 0x800700aa;
const OOM: u64 = 0x8007000e;
const EMPTY: u64 = 0x8ac81001;
const UNSUPPORTED: u64 = 0x80004001;
const MAX_CONNECTIONS: usize = 8;
const MAX_MEMORY: usize = 1024 * 1024;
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
    streams: u32,
    capacity: usize,
    bytes: usize,
}
fn config(b: &[u8; 24]) -> R<Config> {
    if word(b, 0) != TAG || word(b, 16) != 0 || word(b, 20) != 0 {
        return Err(UNSUPPORTED);
    }
    let streams = word(b, 4);
    let per_stream = word(b, 8);
    let bytes = word(b, 12) as usize;
    if !(1..=32).contains(&streams)
        || !(1..=32).contains(&per_stream)
        || bytes == 0
        || bytes > MAX_MEMORY
    {
        return Err(INVALID);
    }
    Ok(Config {
        streams,
        capacity: (streams * per_stream) as usize,
        bytes,
    })
}
struct Connection {
    cfg: Config,
    memory: u64,
    active: BTreeSet<u32>,
    results: VecDeque<[u8; RESULT_BYTES]>,
    accepted: u32,
    dequeued: u32,
}
impl Connection {
    fn new(cfg: Config, memory: u64) -> Self {
        Self {
            cfg,
            memory,
            active: BTreeSet::new(),
            results: VecDeque::new(),
            accepted: 0,
            dequeued: 0,
        }
    }
    fn prepare(&self, cmd: &[u8; 24]) -> R<([u8; RESULT_BYTES], u32)> {
        let kind = word(cmd, 0);
        let stream = word(cmd, 4);
        if word(cmd, 12) != 0 || !matches!(kind, 1 | 2) {
            return Err(UNSUPPORTED);
        }
        if stream >= self.cfg.streams {
            return Err(INVALID);
        }
        if self.results.len() >= self.cfg.capacity {
            return Err(BUSY);
        }
        if self.active.contains(&stream) == (kind == 1) {
            return Err(BUSY);
        }
        let total = self.accepted.checked_add(1).ok_or(OOM)?;
        let mut result = [0; RESULT_BYTES];
        // Fixture record: command identity and zero payload size. No PCM output.
        result[..24].copy_from_slice(cmd);
        Ok((result, total))
    }
    fn commit(&mut self, cmd: &[u8; 24], result: [u8; RESULT_BYTES], total: u32) {
        let stream = word(cmd, 4);
        if word(cmd, 0) == 1 {
            self.active.insert(stream);
        } else {
            self.active.remove(&stream);
        }
        self.results.push_back(result);
        self.accepted = total;
    }
    fn idle(&self) -> bool {
        self.active.is_empty() && self.results.is_empty()
    }
}
#[derive(Default)]
struct State {
    next: u64,
    connections: BTreeMap<u64, Connection>,
}
impl State {
    fn invoke(&mut self, name: &str, a: &Win64Args, m: &mut GuestMemory) -> R<u64> {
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
            // No event support: fixture config explicitly requires options zero.
            if m.write_bytes(y, &out).is_err() || m.write_u64(z, h).is_err() {
                m.release_heap_allocation(PROCESS_HEAP, memory);
                return Err(INVALID);
            }
            self.connections.insert(h, Connection::new(cfg, memory));
            self.next = next;
            return Ok(0);
        }
        let c = self.connections.get_mut(&x).ok_or(INVALID)?;
        if m.heap_allocation_size(PROCESS_HEAP, c.memory) != Some(c.cfg.bytes) {
            return Err(INVALID);
        }
        match name {
            "XApuEnqueueCommand" => {
                let cmd = read::<24>(m, y)?;
                let (result, total) = c.prepare(&cmd)?;
                if z != 0 {
                    span(m, z, 4, "write")?;
                    if !disjoint(y, 24, z, 4) {
                        return Err(INVALID);
                    }
                    m.write_u32(z, total).map_err(|_| INVALID)?;
                }
                c.commit(&cmd, result, total);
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
                let result = c.results.front().ok_or(EMPTY)?;
                span(m, y, RESULT_BYTES, "write")?;
                let next = c.dequeued.checked_add(1).ok_or(OOM)?;
                m.write_bytes(y, result).map_err(|_| INVALID)?;
                c.results.pop_front();
                c.dequeued = next;
                Ok(0)
            }
            "XApuDisconnect" => {
                if y != 0 {
                    return Err(UNSUPPORTED);
                }
                if !c.idle() {
                    return Err(BUSY);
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
pub(super) fn register(registry: &mut ImportRegistry) {
    let state = Arc::new(Mutex::new(State::default()));
    for name in [
        "XApuConnect",
        "XApuEnqueueCommand",
        "XApuGetResultCount",
        "XApuDequeueResult",
        "XApuDisconnect",
    ] {
        let shared = Arc::clone(&state);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared
                .lock()
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            match s.invoke(name, a, m) {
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
    fn cmd(kind: u32, stream: u32, seq: u32) -> [u8; 24] {
        let mut b = [0; 24];
        for (i, v) in [kind, stream, seq].into_iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
    fn conn(capacity: usize) -> Connection {
        Connection::new(
            Config {
                streams: 2,
                capacity,
                bytes: 4096,
            },
            0x1000,
        )
    }
    fn enqueue(c: &mut Connection, b: [u8; 24]) -> R<()> {
        let (r, n) = c.prepare(&b)?;
        c.commit(&b, r, n);
        Ok(())
    }
    #[test]
    fn wave41_fifo() {
        let mut c = conn(2);
        enqueue(&mut c, cmd(1, 0, 7)).unwrap();
        enqueue(&mut c, cmd(2, 0, 8)).unwrap();
        assert_eq!(c.accepted, 2);
        assert_eq!(word(&c.results.pop_front().unwrap(), 8), 7);
        assert_eq!(word(&c.results.pop_front().unwrap(), 8), 8);
        assert!(c.idle());
    }
    #[test]
    fn wave41_rejections_are_transactional() {
        let mut c = conn(1);
        assert_eq!(enqueue(&mut c, cmd(3, 0, 1)), Err(UNSUPPORTED));
        assert_eq!(enqueue(&mut c, cmd(2, 0, 1)), Err(BUSY));
        assert_eq!(enqueue(&mut c, cmd(1, 2, 1)), Err(INVALID));
        enqueue(&mut c, cmd(1, 0, 1)).unwrap();
        assert_eq!(enqueue(&mut c, cmd(2, 0, 2)), Err(BUSY));
        assert_eq!(c.accepted, 1);
        assert!(c.active.contains(&0));
        c.results.pop_front();
        assert_eq!(enqueue(&mut c, cmd(1, 0, 2)), Err(BUSY));
        enqueue(&mut c, cmd(2, 0, 2)).unwrap();
        assert!(!c.active.contains(&0));
    }
    #[test]
    fn wave41_config() {
        let mut b = [0; 24];
        assert_eq!(config(&b), Err(UNSUPPORTED));
        for (i, v) in [TAG, 2, 4, 4096, 0, 0].into_iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            config(&b),
            Ok(Config {
                streams: 2,
                capacity: 8,
                bytes: 4096
            })
        );
        b[20] = 1;
        assert_eq!(config(&b), Err(UNSUPPORTED));
        assert!(!disjoint(u64::MAX, 4, 0, 1));
    }
}
