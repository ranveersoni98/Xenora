// SPDX-License-Identifier: GPL-3.0-or-later
//! Original tagged DSP fixture; not the native Xbox XDsp ABI.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const DLL: &str = "chad.dll";
const TAG: u64 = 0x3150_5344_4152_4f4e;
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const UNSUPPORTED: u64 = 0x80004001;
const ACTIVE: u64 = 0x8ac810a4;
const MAX_CLIENTS: usize = 8;
const MAX_STREAMS: usize = 32;
const MAX_TAPS: usize = 32;
const MAX_SAMPLES: usize = 4096;
type R<T> = Result<T, u64>;

fn bounded(v: u64, max: usize) -> R<usize> {
    let n = usize::try_from(v).map_err(|_| INVALID)?;
    if n == 0 || n > max {
        Err(INVALID)
    } else {
        Ok(n)
    }
}
fn span(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
fn samples(m: &GuestMemory, p: u64, n: usize) -> R<Vec<i16>> {
    span(m, p, n * 2, "read")?;
    let mut bytes = vec![0; n * 2];
    m.read_bytes(p, &mut bytes).map_err(|_| INVALID)?;
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect())
}
fn write_handle(m: &mut GuestMemory, p: u64, h: u64) -> R<()> {
    span(m, p, 8, "write")?;
    m.write_u64(p, h).map_err(|_| INVALID)
}
#[derive(Clone)]
struct Filter {
    taps: Vec<i16>,
    history: VecDeque<i16>,
}
impl Filter {
    fn new(taps: Vec<i16>) -> R<Self> {
        bounded(taps.len() as u64, MAX_TAPS)?;
        let history = VecDeque::from(vec![0; taps.len()]);
        Ok(Self { taps, history })
    }
    fn process(&mut self, input: &[i16]) -> Vec<i16> {
        input
            .iter()
            .map(|&v| {
                self.history.pop_back();
                self.history.push_front(v);
                let sum: i64 = self
                    .taps
                    .iter()
                    .zip(&self.history)
                    .map(|(&a, &b)| i64::from(a) * i64::from(b))
                    .sum();
                (sum / 32768).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
            })
            .collect()
    }
}
struct Client {
    limit: usize,
}
struct Stream {
    client: u64,
    filter: Filter,
}
#[derive(Default)]
struct State {
    next: u64,
    clients: BTreeMap<u64, Client>,
    streams: BTreeMap<u64, Stream>,
}
impl State {
    fn next_handle(&self) -> R<(u64, u64)> {
        let n = self.next.checked_add(1).ok_or(OOM)?;
        if n > 0xffff_ffff {
            return Err(OOM);
        }
        Ok((n, 0x4453_5000_0000 | n))
    }
    fn connect(
        &mut self,
        m: &mut GuestMemory,
        tag: u64,
        limit: u64,
        out: u64,
        reserved: u64,
    ) -> R<u64> {
        if tag != TAG || reserved != 0 {
            return Err(UNSUPPORTED);
        }
        let limit = bounded(limit, MAX_STREAMS)?;
        if self.clients.len() >= MAX_CLIENTS {
            return Err(OOM);
        }
        let (n, h) = self.next_handle()?;
        write_handle(m, out, h)?;
        self.clients.insert(h, Client { limit });
        self.next = n;
        Ok(0)
    }
    fn can_activate(&self, client: u64) -> R<()> {
        let c = self.clients.get(&client).ok_or(INVALID)?;
        if self.streams.len() >= MAX_STREAMS
            || self.streams.values().filter(|s| s.client == client).count() >= c.limit
        {
            return Err(OOM);
        }
        Ok(())
    }
    fn activate(
        &mut self,
        m: &mut GuestMemory,
        client: u64,
        ptr: u64,
        count: u64,
        out: u64,
    ) -> R<u64> {
        self.can_activate(client)?;
        let count = bounded(count, MAX_TAPS)?;
        let filter = Filter::new(samples(m, ptr, count)?)?;
        let (n, h) = self.next_handle()?;
        write_handle(m, out, h)?;
        self.streams.insert(h, Stream { client, filter });
        self.next = n;
        Ok(0)
    }
    fn submit(
        &mut self,
        m: &mut GuestMemory,
        stream: u64,
        input: u64,
        output: u64,
        count: u64,
    ) -> R<u64> {
        let s = self.streams.get_mut(&stream).ok_or(INVALID)?;
        let n = bounded(count, MAX_SAMPLES)?;
        span(m, output, n * 2, "write")?;
        let data = samples(m, input, n)?;
        // Snapshot input before writing, including overlapping or in-place buffers.
        let mut next = s.filter.clone();
        let bytes: Vec<u8> = next
            .process(&data)
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        m.write_bytes(output, &bytes).map_err(|_| INVALID)?;
        s.filter = next;
        Ok(0)
    }
    fn deactivate(&mut self, stream: u64) -> R<u64> {
        self.streams.remove(&stream).ok_or(INVALID)?;
        Ok(0)
    }
    fn disconnect(&mut self, client: u64) -> R<u64> {
        if !self.clients.contains_key(&client) {
            return Err(INVALID);
        }
        if self.streams.values().any(|s| s.client == client) {
            return Err(ACTIVE);
        }
        self.clients.remove(&client);
        Ok(0)
    }
    fn invoke(&mut self, name: &str, a: &Win64Args, m: &mut GuestMemory) -> R<u64> {
        let (x, y, z, w) = (a.rcx, a.rdx, a.r8, a.r9);
        match name {
            "XDspConnectWithMaximumStreamLimit" => self.connect(m, x, y, z, w),
            "XDspActivate" => self.activate(m, x, y, z, w),
            "XDspSubmitCommand" => self.submit(m, x, y, z, w),
            "XDspDeactivate" => self.deactivate(x),
            "XDspDisconnect" => self.disconnect(x),
            _ => Err(UNSUPPORTED),
        }
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
    let state = Arc::new(Mutex::new(State::default()));
    for name in [
        "XDspConnectWithMaximumStreamLimit",
        "XDspActivate",
        "XDspSubmitCommand",
        "XDspDeactivate",
        "XDspDisconnect",
    ] {
        let state = Arc::clone(&state);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut state = state
                .lock()
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            Ok(state.invoke(name, a, m).unwrap_or_else(|e| e))
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave43_filter_history() {
        let mut f = Filter::new(vec![16384, 16384]).unwrap();
        assert_eq!(f.process(&[1000, 3000]), vec![500, 2000]);
        assert_eq!(f.process(&[5000, -1000]), vec![4000, 2000]);
        let mut other = Filter::new(vec![16384, 16384]).unwrap();
        assert_eq!(other.process(&[1000]), vec![500]);
    }
    #[test]
    fn wave43_filter_bounds() {
        assert!(matches!(Filter::new(vec![]), Err(INVALID)));
        assert!(matches!(Filter::new(vec![0; MAX_TAPS + 1]), Err(INVALID)));
        let mut f = Filter::new(vec![32767, 32767]).unwrap();
        assert_eq!(f.process(&[30000, 30000]), vec![29999, 32767]);
        let mut f = Filter::new(vec![32767, 32767]).unwrap();
        assert_eq!(f.process(&[-30000, -30000]), vec![-29999, -32768]);
        assert_eq!(bounded(4097, MAX_SAMPLES), Err(INVALID));
    }
    #[test]
    fn wave43_lifecycle() {
        let mut s = State::default();
        s.clients.insert(1, Client { limit: 1 });
        assert_eq!(s.can_activate(1), Ok(()));
        s.streams.insert(
            2,
            Stream {
                client: 1,
                filter: Filter::new(vec![16384]).unwrap(),
            },
        );
        assert_eq!(s.can_activate(1), Err(OOM));
        assert_eq!(s.disconnect(1), Err(ACTIVE));
        assert_eq!(s.deactivate(2), Ok(0));
        assert_eq!(s.deactivate(2), Err(INVALID));
        assert_eq!(s.disconnect(1), Ok(0));
        assert_eq!(s.can_activate(1), Err(INVALID));
    }
}
