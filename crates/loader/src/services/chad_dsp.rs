// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous guest DSP completion. No convolution engine.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "chad.dll";
const POINTER: u64 = 0x80004003;
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const UNSUPPORTED: u64 = 0x80004001;
const ACTIVE: u64 = 0x8ac810a4;
const MAX_CLIENTS: usize = 8;
const MAX_STREAMS: usize = 256;
type R<T> = Result<T, u64>;
fn span(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
struct Stream {
    client: u64,
    status: u64,
    frames: usize,
    channels: usize,
    dry: bool,
}
#[derive(Default)]
struct State {
    next: u64,
    clients: BTreeMap<u64, usize>,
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

    fn connect(&mut self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        let channels = a.get(4, m).map_err(|_| INVALID)? as u32;
        let out = a.get(5, m).map_err(|_| POINTER)?;
        let limit = a.r9 as u32 as usize;
        if a.rcx == 0
            || !(65536..=0x1f400000).contains(&(a.rdx as u32))
            || a.r8 as u32 > 128
            || limit > MAX_STREAMS
            || channels > 2
        {
            return Err(INVALID);
        }
        if self.clients.len() >= MAX_CLIENTS {
            return Err(OOM);
        }
        let (n, h) = self.next_handle()?;
        m.write_u64(out, h).map_err(|_| POINTER)?;
        self.clients.insert(h, limit);
        self.next = n;
        Ok(0)
    }
    fn activate(
        &mut self,
        m: &mut GuestMemory,
        client: u64,
        p: u64,
        status_out: u64,
        out: u64,
    ) -> R<u64> {
        let limit = *self.clients.get(&client).ok_or(INVALID)?;
        span(m, p, 28, "read")?;
        let field = |i| m.read_u32(p + i).map_err(|_| INVALID);
        let (kind, options, frames, channels) = (
            field(0)?,
            field(4)?,
            field(8)? as usize,
            field(12)? as usize,
        );
        // The packed IR length and pointer at offsets 16 and 20 are unused in dry mode.
        if !matches!(frames, 512 | 1024 | 2048)
            || !matches!(channels, 1 | 2)
            || (channels == 1 && options & 10 != 0)
            || (if kind == 1 {
                frames == 2048 || options & 4 != 0
            } else {
                channels != 1
            })
        {
            return Err(INVALID);
        }
        if self.streams.values().filter(|s| s.client == client).count() >= limit {
            return Err(OOM);
        }
        for ptr in [status_out, out] {
            span(m, ptr, 8, "write").map_err(|_| POINTER)?;
        }
        let (n, h) = self.next_handle()?;
        let status = m
            .map_heap_allocation(crate::memory::PROCESS_HEAP, 16)
            .map_err(|_| OOM)?;
        m.write_bytes(status, &[0; 16]).map_err(|_| INVALID)?;
        m.write_u64(status_out, status).map_err(|_| POINTER)?;
        m.write_u64(out, h).map_err(|_| POINTER)?;
        self.streams.insert(
            h,
            Stream {
                client,
                status,
                frames,
                channels,
                dry: kind == 1,
            },
        );
        self.next = n;
        Ok(0)
    }
    fn submit(&self, m: &mut GuestMemory, h: u64, p: u64, ticket: u64) -> R<u64> {
        let s = self.streams.get(&h).ok_or(INVALID)?;
        span(m, p, 32, "read")?;
        if ticket != 0 {
            span(m, ticket, 4, "write")?;
        }
        span(m, s.status, 16, "write")?;
        let next = m.read_u32(s.status).map_err(|_| INVALID)?.wrapping_add(1);
        let input = m.read_u64(p + 8).map_err(|_| INVALID)?;
        let output = m.read_u64(p + 16).map_err(|_| INVALID)?;
        if output != 0 {
            let mut data = vec![0; s.frames * s.channels * 4];
            if s.dry && input != 0 {
                m.read_bytes(input, &mut data).map_err(|_| INVALID)?;
                let start = f32::from_bits(m.read_u32(p).map_err(|_| INVALID)?);
                let end = f32::from_bits(m.read_u32(p + 4).map_err(|_| INVALID)?);
                let step = (end - start) / s.frames as f32;
                for (i, sample) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *sample = (f32::from_le_bytes(*sample)
                        * (start + step * (i / s.channels) as f32))
                        .to_le_bytes();
                }
            }
            m.write_bytes(output, &data).map_err(|_| INVALID)?;
        }
        m.write_u32(s.status, next).map_err(|_| INVALID)?;
        m.write_u32(s.status + 12, 0).map_err(|_| INVALID)?;
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        m.write_u32(s.status + 4, next).map_err(|_| INVALID)?;
        if ticket != 0 {
            m.write_u32(ticket, next).map_err(|_| INVALID)?;
        }
        Ok(0)
    }
    fn deactivate(&mut self, m: &mut GuestMemory, h: u64) -> R<u64> {
        let s = self.streams.remove(&h).ok_or(INVALID)?;
        m.release_heap_allocation(crate::memory::PROCESS_HEAP, s.status);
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
            "XDspConnectWithMaximumStreamLimit" => self.connect(m, a),
            "XDspActivate" => self.activate(m, x, y, z, w),
            "XDspSubmitCommand" => self.submit(m, x, y, z),
            "XDspDeactivate" => self.deactivate(m, x),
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
    use crate::memory::PROCESS_HEAP;
    #[test]
    fn unsupported_stream_silences_and_wraps_ticket() {
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let mut state = State::default();
        state.clients.insert(1, 1);
        m.write_u32(p, 99).unwrap();
        m.write_u32(p + 8, 512).unwrap();
        m.write_u32(p + 12, 2).unwrap();
        assert_eq!(state.activate(&mut m, 1, p, p + 32, p + 40), Err(INVALID));
        m.write_u32(p + 12, 1).unwrap();
        state.activate(&mut m, 1, p, p + 32, p + 40).unwrap();
        let h = m.read_u64(p + 40).unwrap();
        let status = m.read_u64(p + 32).unwrap();
        m.write_u32(status, u32::MAX).unwrap();
        m.write_u32(status + 4, u32::MAX).unwrap();
        m.write_u64(p + 80, p + 256).unwrap();
        m.write_bytes(p + 256, &[255; 2048]).unwrap();
        state.submit(&mut m, h, p + 64, 0).unwrap();
        assert_eq!(m.read_u64(status).unwrap(), 0);
        assert_eq!(m.read_u64(p + 256).unwrap(), 0);
        assert_eq!(m.read_u64(p + 256 + 2040).unwrap(), 0);
        assert_eq!(state.deactivate(&mut m, h), Ok(0));
        assert_eq!(state.deactivate(&mut m, h), Err(INVALID));
        assert_eq!(state.disconnect(1), Ok(0));
    }
}
