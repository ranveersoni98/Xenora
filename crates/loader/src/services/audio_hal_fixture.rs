// SPDX-License-Identifier: GPL-3.0-or-later
//! Original, bounded guest audio HAL fixture. Not the Xbox APU/DSP ABI.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const DLL: &str = "xenora_audio_fixture.dll";
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const BUSY: u64 = 0x800700aa;
const EMPTY: u64 = 0x80070103;
const SMALL: u64 = 0x8007007a;
const LIMIT: u64 = 0x80004005;
const MAX_HEAP: usize = 4 * 1024 * 1024;
const MAX_TOTAL: usize = 16 * 1024 * 1024;
const MAX_SAMPLES: usize = 4096;
const MAX_OBJECTS: usize = 32;
const MAX_ALLOCATIONS: usize = 256;
const MAX_QUEUE: usize = 32;
const MAX_GAIN: i32 = 65536;
const SHAPE_BYTES: usize = 64;
type AResult<T> = Result<T, u64>;

fn check(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> AResult<()> {
    if p == 0 || n == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
fn put(m: &mut GuestMemory, p: u64, v: u64) -> AResult<()> {
    m.write_u64(p, v).map_err(|_| INVALID)
}
fn count(v: u64, max: usize) -> AResult<usize> {
    let n = usize::try_from(v).map_err(|_| INVALID)?;
    if n == 0 || n > max {
        Err(INVALID)
    } else {
        Ok(n)
    }
}
fn align_up(v: u64, a: u64) -> AResult<u64> {
    if a == 0 || !a.is_power_of_two() || a > 4096 {
        return Err(INVALID);
    }
    v.checked_add(a - 1).map(|x| x & !(a - 1)).ok_or(INVALID)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    size: usize,
    shape: bool,
}
struct Heap {
    base: u64,
    capacity: usize,
    blocks: BTreeMap<u64, Block>,
}
impl Heap {
    fn find_space(&self, n: usize, alignment: u64) -> AResult<u64> {
        if n == 0 || n > self.capacity || self.blocks.len() >= MAX_ALLOCATIONS {
            return Err(OOM);
        }
        let end = self.base.checked_add(self.capacity as u64).ok_or(INVALID)?;
        let mut cursor = self.base;
        for (&ptr, b) in &self.blocks {
            let candidate = align_up(cursor, alignment)?;
            if candidate.checked_add(n as u64).ok_or(INVALID)? <= ptr {
                return Ok(candidate);
            }
            cursor = ptr.checked_add(b.size as u64).ok_or(INVALID)?;
        }
        let candidate = align_up(cursor, alignment)?;
        if candidate.checked_add(n as u64).ok_or(INVALID)? <= end {
            Ok(candidate)
        } else {
            Err(OOM)
        }
    }
    fn contains(&self, p: u64, n: usize) -> bool {
        if n == 0 {
            return false;
        }
        self.blocks
            .range(..=p)
            .next_back()
            .is_some_and(|(&start, b)| {
                p.checked_sub(start)
                    .and_then(|off| off.checked_add(n as u64))
                    .is_some_and(|end| end <= b.size as u64)
            })
    }
    fn free(&mut self, p: u64, shape: bool) -> AResult<()> {
        let b = self.blocks.get(&p).ok_or(INVALID)?;
        if b.shape != shape {
            return Err(INVALID);
        }
        self.blocks.remove(&p);
        Ok(())
    }
}
fn gain(v: u64) -> AResult<i32> {
    // Fixture accepts a nonnegative Q15 gain in [0,2].
    if v > MAX_GAIN as u64 {
        Err(INVALID)
    } else {
        Ok(v as i32)
    }
}
fn scale(v: i16, g: i32) -> i16 {
    ((i64::from(v) * i64::from(g)) / 32768).clamp(i16::MIN as i64, i16::MAX as i64) as i16
}
fn read_pcm(m: &GuestMemory, p: u64, n: usize) -> AResult<Vec<i16>> {
    check(m, p, n * 2, "read")?;
    let mut data = vec![0; n * 2];
    m.read_bytes(p, &mut data).map_err(|_| INVALID)?;
    Ok(data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect())
}
fn write_pcm(m: &mut GuestMemory, p: u64, data: &[i16]) -> AResult<()> {
    let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
    m.write_bytes(p, &bytes).map_err(|_| INVALID)
}
struct Queue {
    capacity: usize,
    results: VecDeque<Vec<i16>>,
}
impl Queue {
    fn enqueue(&mut self, mut samples: Vec<i16>, g: i32) -> AResult<()> {
        if self.results.len() >= self.capacity {
            return Err(BUSY);
        }
        for v in &mut samples {
            *v = scale(*v, g);
        }
        self.results.push_back(samples);
        Ok(())
    }
}
struct Client {
    limit: usize,
}
struct Stream {
    client: u64,
    channels: usize,
    previous: [i16; 2],
}
impl Stream {
    // Original fixture DSP: two-tap moving average per channel, then gain.
    fn process(&mut self, samples: &mut [i16], g: i32) {
        for frame in samples.chunks_exact_mut(self.channels) {
            for (c, v) in frame.iter_mut().enumerate() {
                let current = *v;
                let average = (i32::from(current) + i32::from(self.previous[c])) / 2;
                self.previous[c] = current;
                *v = scale(average as i16, g);
            }
        }
    }
}
#[derive(Default)]
struct Audio {
    next: u64,
    heaps: BTreeMap<u64, Heap>,
    queues: BTreeMap<u64, Queue>,
    clients: BTreeMap<u64, Client>,
    streams: BTreeMap<u64, Stream>,
}
impl Audio {
    fn handle(&mut self) -> AResult<u64> {
        self.next = self.next.checked_add(1).ok_or(LIMIT)?;
        Ok(self.next)
    }
    fn heap(&self, h: u64) -> AResult<&Heap> {
        self.heaps.get(&h).ok_or(INVALID)
    }
    fn allocate(
        &mut self,
        m: &mut GuestMemory,
        h: u64,
        n: usize,
        a: u64,
        out: u64,
        shape: bool,
    ) -> AResult<u64> {
        check(m, out, 8, "write")?;
        let heap = self.heaps.get_mut(&h).ok_or(INVALID)?;
        let p = heap.find_space(n, a)?;
        check(m, p, n, "write")?;
        // Reject an output cell that aliases the newly allocated range.
        if out < p + n as u64 && p < out + 8 {
            return Err(INVALID);
        }
        m.write_bytes(p, &vec![0; n]).map_err(|_| INVALID)?;
        put(m, out, p)?;
        heap.blocks.insert(p, Block { size: n, shape });
        Ok(0)
    }
    fn invoke(&mut self, op: usize, a: &Win64Args, m: &mut GuestMemory) -> AResult<u64> {
        let (x, y, z, w) = (a.rcx, a.rdx, a.r8, a.r9);
        match op {
            0 => {
                // HeapCreate(bytes,out_handle)
                let n = count(x, MAX_HEAP)?;
                check(m, y, 8, "write")?;
                if self.heaps.len() >= MAX_OBJECTS
                    || self.heaps.values().map(|h| h.capacity).sum::<usize>() + n > MAX_TOTAL
                {
                    return Err(OOM);
                }
                let h = self.handle()?;
                let base = m.map_heap_allocation(PROCESS_HEAP, n).map_err(|_| OOM)?;
                if let Err(e) = put(m, y, h) {
                    m.release_heap_allocation(PROCESS_HEAP, base);
                    return Err(e);
                }
                self.heaps.insert(
                    h,
                    Heap {
                        base,
                        capacity: n,
                        blocks: BTreeMap::new(),
                    },
                );
                Ok(0)
            }
            1 => {
                // HeapDestroy(handle)
                let h = self.heap(x)?;
                if !h.blocks.is_empty() {
                    return Err(BUSY);
                }
                if !m.release_heap_allocation(PROCESS_HEAP, h.base) {
                    return Err(INVALID);
                }
                self.heaps.remove(&x);
                Ok(0)
            }
            2 => {
                // ApuAlloc(handle,bytes,alignment,out_ptr)
                let n = count(y, MAX_HEAP)?;
                self.allocate(m, x, n, z, w, false)
            }
            3 => {
                self.heaps.get_mut(&x).ok_or(INVALID)?.free(y, false)?;
                Ok(0)
            }
            4 => {
                // MapVirtual(handle,ptr,len,out_offset)
                let n = count(z, MAX_HEAP)?;
                let h = self.heap(x)?;
                if !h.contains(y, n) {
                    return Err(INVALID);
                }
                check(m, y, n, "read")?;
                check(m, w, 8, "write")?;
                put(m, w, y - h.base)?;
                Ok(0)
            }
            5 => {
                // MapApu(handle,offset,len,out_ptr)
                let n = count(z, MAX_HEAP)?;
                let h = self.heap(x)?;
                let p = h.base.checked_add(y).ok_or(INVALID)?;
                if !h.contains(p, n) {
                    return Err(INVALID);
                }
                check(m, p, n, "read")?;
                check(m, w, 8, "write")?;
                put(m, w, p)?;
                Ok(0)
            }
            6 => {
                // IsValid(handle,ptr,len), returns 0/1 not HRESULT
                let valid = count(z, MAX_HEAP).ok().is_some_and(|n| {
                    self.heaps.get(&x).is_some_and(|h| h.contains(y, n))
                        && check(m, y, n, "read").is_ok()
                });
                Ok(u64::from(valid))
            }
            7 => {
                let n = count(y, 128)? * SHAPE_BYTES;
                self.allocate(m, x, n, 64, z, true)
            }
            8 => {
                self.heaps.get_mut(&x).ok_or(INVALID)?.free(y, true)?;
                Ok(0)
            }
            9 => {
                // QueueConnect(capacity,out)
                let n = count(x, MAX_QUEUE)?;
                check(m, y, 8, "write")?;
                if self.queues.len() >= MAX_OBJECTS {
                    return Err(OOM);
                }
                let h = self.handle()?;
                put(m, y, h)?;
                self.queues.insert(
                    h,
                    Queue {
                        capacity: n,
                        results: VecDeque::new(),
                    },
                );
                Ok(0)
            }
            10 => {
                // QueueEnqueue(handle,PCM pointer,samples,gain)
                let q = self.queues.get_mut(&x).ok_or(INVALID)?;
                if q.results.len() >= q.capacity {
                    return Err(BUSY);
                }
                let n = count(z, MAX_SAMPLES)?;
                let g = gain(w)?;
                q.enqueue(read_pcm(m, y, n)?, g)?;
                Ok(0)
            }
            11 => {
                // QueueResultCount(handle,out_count)
                let q = self.queues.get(&x).ok_or(INVALID)?;
                check(m, y, 8, "write")?;
                put(m, y, q.results.len() as u64)?;
                Ok(0)
            }
            12 => {
                // QueueDequeue(handle,out_samples,capacity,out_count)
                let q = self.queues.get_mut(&x).ok_or(INVALID)?;
                let cap = count(z, MAX_SAMPLES)?;
                check(m, w, 8, "write")?;
                let v = q.results.front().ok_or(EMPTY)?;
                if cap < v.len() {
                    return Err(SMALL);
                }
                let n = v.len();
                check(m, y, n * 2, "write")?;
                if w < y + (n * 2) as u64 && y < w + 8 {
                    return Err(INVALID);
                }
                write_pcm(m, y, v)?;
                put(m, w, n as u64)?;
                q.results.pop_front();
                Ok(0)
            }
            13 => {
                let q = self.queues.get(&x).ok_or(INVALID)?;
                if !q.results.is_empty() {
                    return Err(BUSY);
                }
                self.queues.remove(&x);
                Ok(0)
            }
            14 => {
                // DspConnect(max_streams,out)
                let limit = count(x, MAX_OBJECTS)?;
                check(m, y, 8, "write")?;
                if self.clients.len() >= MAX_OBJECTS {
                    return Err(OOM);
                }
                let h = self.handle()?;
                put(m, y, h)?;
                self.clients.insert(h, Client { limit });
                Ok(0)
            }
            15 => {
                // DspActivate(client,channels,out_stream)
                let channels = count(y, 2)?;
                check(m, z, 8, "write")?;
                let c = self.clients.get(&x).ok_or(INVALID)?;
                if self.streams.len() >= MAX_OBJECTS
                    || self.streams.values().filter(|s| s.client == x).count() >= c.limit
                {
                    return Err(BUSY);
                }
                let h = self.handle()?;
                put(m, z, h)?;
                self.streams.insert(
                    h,
                    Stream {
                        client: x,
                        channels,
                        previous: [0; 2],
                    },
                );
                Ok(0)
            }
            16 => {
                // DspSubmit(stream,inout_pcm,frames,gain)
                let s = self.streams.get_mut(&x).ok_or(INVALID)?;
                let n = count(z, MAX_SAMPLES / s.channels)? * s.channels;
                let g = gain(w)?;
                check(m, y, n * 2, "write")?;
                let mut pcm = read_pcm(m, y, n)?;
                s.process(&mut pcm, g);
                write_pcm(m, y, &pcm)?;
                Ok(0)
            }
            17 => {
                self.streams.remove(&x).ok_or(INVALID)?;
                Ok(0)
            }
            18 => {
                if !self.clients.contains_key(&x) {
                    return Err(INVALID);
                }
                if self.streams.values().any(|s| s.client == x) {
                    return Err(BUSY);
                }
                self.clients.remove(&x);
                Ok(0)
            }
            _ => Err(INVALID),
        }
    }
}
const NAMES: [&str; 19] = [
    "HeapCreate",
    "HeapDestroy",
    "ApuAlloc",
    "ApuFree",
    "MapVirtual",
    "MapApu",
    "IsValid",
    "ShapeAlloc",
    "ShapeFree",
    "QueueConnect",
    "QueueEnqueue",
    "QueueResultCount",
    "QueueDequeue",
    "QueueDisconnect",
    "DspConnect",
    "DspActivate",
    "DspSubmit",
    "DspDeactivate",
    "DspDisconnect",
];
pub(super) fn register(registry: &mut ImportRegistry) {
    let state = Arc::new(Mutex::new(Audio::default()));
    for (op, name) in NAMES.iter().enumerate() {
        let s = Arc::clone(&state);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut audio = s.lock().map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            Ok(audio.invoke(op, a, m).unwrap_or_else(|e| e))
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn heap() -> Heap {
        Heap {
            base: 0x1000,
            capacity: 256,
            blocks: BTreeMap::new(),
        }
    }
    #[test]
    fn wave26_align() {
        assert_eq!(align_up(0x1001, 64), Ok(0x1040));
        assert_eq!(align_up(0, 3), Err(INVALID));
        assert_eq!(align_up(u64::MAX, 2), Err(INVALID));
    }
    #[test]
    fn wave26_first_fit() {
        let mut h = heap();
        h.blocks.insert(
            0x1040,
            Block {
                size: 64,
                shape: false,
            },
        );
        assert_eq!(h.find_space(64, 64), Ok(0x1000));
        h.blocks.insert(
            0x1000,
            Block {
                size: 64,
                shape: false,
            },
        );
        assert_eq!(h.find_space(64, 64), Ok(0x1080));
    }
    #[test]
    fn wave26_exhaustion() {
        let mut h = heap();
        h.blocks.insert(
            h.base,
            Block {
                size: 256,
                shape: false,
            },
        );
        assert_eq!(h.find_space(1, 1), Err(OOM));
    }
    #[test]
    fn wave26_map_bounds() {
        let mut h = heap();
        h.blocks.insert(
            0x1040,
            Block {
                size: 32,
                shape: false,
            },
        );
        assert!(h.contains(0x105f, 1));
        assert!(!h.contains(0x105f, 2));
        assert!(!h.contains(0x1040, 0));
        assert!(!h.contains(u64::MAX, 2));
    }
    #[test]
    fn wave26_free_kind() {
        let mut h = heap();
        h.blocks.insert(
            h.base,
            Block {
                size: 64,
                shape: true,
            },
        );
        assert_eq!(h.free(h.base, false), Err(INVALID));
        assert_eq!(h.free(h.base, true), Ok(()));
        assert_eq!(h.free(h.base, true), Err(INVALID));
    }
    #[test]
    fn wave26_reuse() {
        let mut h = heap();
        h.blocks.insert(
            h.base,
            Block {
                size: 64,
                shape: false,
            },
        );
        h.free(h.base, false).unwrap();
        assert_eq!(h.find_space(64, 64), Ok(h.base));
    }
    #[test]
    fn wave26_gain() {
        assert_eq!(scale(16000, 16384), 8000);
        assert_eq!(scale(20000, 65536), 32767);
        assert_eq!(scale(-20000, 65536), -32768);
        assert_eq!(scale(100, 0), 0);
        assert_eq!(gain(65537), Err(INVALID));
    }
    #[test]
    fn wave26_fifo() {
        let mut q = Queue {
            capacity: 2,
            results: VecDeque::new(),
        };
        q.enqueue(vec![10], 32768).unwrap();
        q.enqueue(vec![20], 32768).unwrap();
        assert_eq!(q.enqueue(vec![30], 32768), Err(BUSY));
        assert_eq!(q.results.pop_front(), Some(vec![10]));
        assert_eq!(q.results.pop_front(), Some(vec![20]));
    }
    #[test]
    fn wave26_dsp_mono() {
        let mut s = Stream {
            client: 1,
            channels: 1,
            previous: [0; 2],
        };
        let mut a = [1000, 3000];
        s.process(&mut a, 32768);
        assert_eq!(a, [500, 2000]);
        let mut b = [5000];
        s.process(&mut b, 32768);
        assert_eq!(b, [4000]);
    }
    #[test]
    fn wave26_dsp_stereo() {
        let mut s = Stream {
            client: 1,
            channels: 2,
            previous: [0; 2],
        };
        let mut a = [2000, -2000, 4000, -4000];
        s.process(&mut a, 32768);
        assert_eq!(a, [1000, -1000, 3000, -3000]);
    }
}
