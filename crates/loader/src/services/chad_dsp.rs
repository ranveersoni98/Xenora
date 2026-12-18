// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous guest DSP completion. Mono convolution streams with a
//! supplied impulse response run partitioned frequency-domain convolution;
//! other accepted streams pass their input through the command gain ramp.
//! A null input buffer is the only case that writes silence.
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
const CONVOLUTION: u32 = 1;
const IR_SENTINEL: u32 = 0xFFFF_ACE1;
const MAX_IR_FLOATS: usize = 8_388_608;
type R<T> = Result<T, u64>;
fn span(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
/// Accelerate/vDSP on native ARM64 macOS; elsewhere the scalar radix-2
/// transform below remains the fallback. `vDSP_Length` is `unsigned long`
/// and `vDSP_Stride` is `long` (both 64-bit on this LP64 target), so
/// `usize`/`isize` have the same layout; `FFTDirection`/`FFTRadix` are `int`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[repr(C)]
struct DSPSplitComplex {
    realp: *mut f32,
    imagp: *mut f32,
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vDSP_create_fftsetup(log2n: usize, radix: i32) -> *mut std::ffi::c_void;
    fn vDSP_destroy_fftsetup(setup: *mut std::ffi::c_void);
    fn vDSP_fft_zip(
        setup: *mut std::ffi::c_void,
        c: *const DSPSplitComplex,
        ic: isize,
        log2n: usize,
        direction: i32,
    );
    fn vDSP_zvcma(
        a: *const DSPSplitComplex,
        ia: isize,
        b: *const DSPSplitComplex,
        ib: isize,
        c: *const DSPSplitComplex,
        ic: isize,
        d: *mut DSPSplitComplex,
        id: isize,
        n: usize,
    );
    fn vDSP_vclr(c: *mut f32, ic: isize, n: usize);
}
/// `kFFTDirection_Forward` / `kFFTDirection_Inverse` from the vDSP header.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const FFT_FORWARD: i32 = 1;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const FFT_INVERSE: i32 = -1;
/// Partitioned overlap-save convolution for one mono stream. The guest
/// supplies the impulse response as frequency-domain partitions: each
/// partition is `2 * block` floats holding `block` complex bins, and the
/// second half of the output block of an inverse transform is the result.
/// A final partition whose first float is [`IR_SENTINEL`] is a terminator,
/// not response data.
struct Convolution {
    block: usize,
    /// Impulse response with its imaginary part negated at activation
    /// (pre-conjugated). Both multiply-accumulate paths then compute
    /// `conj(ir) * spectrum`: `vDSP_zvcma` conjugates its first operand,
    /// and the scalar fallback below applies the same conjugate.
    ir_re: Vec<f32>,
    ir_im: Vec<f32>,
    ring_re: Vec<f32>,
    ring_im: Vec<f32>,
    ring_head: usize,
    fft_re: Vec<f32>,
    fft_im: Vec<f32>,
    /// Persistent accumulate buffers, reused every block instead of a
    /// per-block heap allocation and zeroed at the head of `process`.
    acc_re: Vec<f32>,
    acc_im: Vec<f32>,
    /// `FFTSetup` for a `2 * block` transform, created once in `new` and
    /// freed by `Drop` on the vDSP path; absent on the scalar fallback.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fft_setup: *mut std::ffi::c_void,
}
/// Scalar radix-2 fallback, used only where vDSP is unavailable.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn fft(re: &mut [f32], im: &mut [f32], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    if n <= 1 {
        return;
    }
    for i in 0..n {
        let j = i.reverse_bits() as usize >> (usize::BITS - n.trailing_zeros());
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0f64 } else { -1.0f64 };
    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        for k in 0..half {
            let angle = sign * std::f64::consts::TAU * k as f64 / len as f64;
            let (s, c) = angle.sin_cos();
            let (wr, wi) = (c as f32, s as f32);
            for base in (0..n).step_by(len) {
                let u = base + k;
                let v = u + half;
                let (tr, ti) = (re[v] * wr - im[v] * wi, re[v] * wi + im[v] * wr);
                re[v] = re[u] - tr;
                im[v] = im[u] - ti;
                re[u] += tr;
                im[u] += ti;
            }
        }
        len <<= 1;
    }
}
impl Convolution {
    fn new(block: usize, ir: &[f32]) -> Option<Self> {
        let width = 2 * block;
        let mut partitions = ir.len() / width;
        if partitions == 0 {
            return None;
        }
        if ir[(partitions - 1) * width].to_bits() == IR_SENTINEL {
            partitions -= 1;
        }
        if partitions == 0 {
            return None;
        }
        let mut ir_re = Vec::with_capacity(partitions * block);
        let mut ir_im = Vec::with_capacity(partitions * block);
        for p in 0..partitions {
            for b in 0..block {
                ir_re.push(ir[p * width + 2 * b]);
                // Pre-conjugate (see the `ir_im` field): both MAC paths
                // compute `conj(ir) * spectrum` from this storage.
                ir_im.push(-ir[p * width + 2 * b + 1]);
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let fft_setup = {
            // Radix 2 for a `2 * block` transform; setup is created once
            // here and freed in `Drop`, never per block.
            let setup = unsafe { vDSP_create_fftsetup(width.trailing_zeros() as usize, 0) };
            if setup.is_null() {
                return None;
            }
            setup
        };
        Some(Self {
            block,
            ir_re,
            ir_im,
            ring_re: vec![0.0; partitions * block],
            ring_im: vec![0.0; partitions * block],
            ring_head: 0,
            fft_re: vec![0.0; width],
            fft_im: vec![0.0; width],
            acc_re: vec![0.0; block],
            acc_im: vec![0.0; block],
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            fft_setup,
        })
    }
    /// In-place `vDSP_fft_zip` on the existing split buffers, twice per
    /// block (forward on the input, inverse before the output copy).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn fft_zip(&mut self, inverse: bool) {
        debug_assert!(!self.fft_setup.is_null());
        debug_assert!((2 * self.block).is_power_of_two());
        let split = DSPSplitComplex {
            realp: self.fft_re.as_mut_ptr(),
            imagp: self.fft_im.as_mut_ptr(),
        };
        // SAFETY: `fft_setup` was created for exactly `2 * block` in `new`
        // and is only used here, under the service `Mutex`; both buffers
        // hold `2 * block` floats for the setup's whole lifetime.
        unsafe {
            vDSP_fft_zip(
                self.fft_setup,
                &split,
                1,
                (2 * self.block).trailing_zeros() as usize,
                if inverse { FFT_INVERSE } else { FFT_FORWARD },
            );
        }
    }
    fn process(&mut self, input: &[f32], gains: [f32; 2], output: &mut [f32]) {
        let block = self.block;
        debug_assert_eq!(input.len(), block);
        debug_assert_eq!(output.len(), block);
        let partitions = self.ir_re.len() / block;
        self.fft_re[..block].copy_from_slice(input);
        self.fft_re[block..].fill(0.0);
        self.fft_im.fill(0.0);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.fft_zip(false);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        fft(&mut self.fft_re, &mut self.fft_im, false);
        let head = self.ring_head;
        self.ring_re[head * block..(head + 1) * block].copy_from_slice(&self.fft_re[..block]);
        self.ring_im[head * block..(head + 1) * block].copy_from_slice(&self.fft_im[..block]);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            // SAFETY: both buffers hold exactly `block` floats and are not
            // aliased by any other live reference for this call.
            unsafe {
                vDSP_vclr(self.acc_re.as_mut_ptr(), 1, block);
                vDSP_vclr(self.acc_im.as_mut_ptr(), 1, block);
            }
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            self.acc_re.fill(0.0);
            self.acc_im.fill(0.0);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            // Raw base pointers avoid holding field borrows across the
            // per-partition calls; the vectors never move during `process`.
            let (ir_re, ir_im) = (
                self.ir_re.as_ptr() as *mut f32,
                self.ir_im.as_ptr() as *mut f32,
            );
            let (ring_re, ring_im) = (
                self.ring_re.as_ptr() as *mut f32,
                self.ring_im.as_ptr() as *mut f32,
            );
            let (acc_re, acc_im) = (self.acc_re.as_mut_ptr(), self.acc_im.as_mut_ptr());
            for k in 0..partitions {
                let slot = if head >= k {
                    head - k
                } else {
                    head + partitions - k
                };
                // SAFETY: `k`/`slot` index whole partitions inside buffers
                // of `partitions * block` floats; `acc` holds `block`
                // floats. `vDSP_zvcma` computes `conj(A) * B + C` into `D`;
                // `A` is the pre-conjugated IR and `C`/`D` intentionally
                // share the accumulator (per-element in-place, verified
                // against the vDSP header maps and the tests below).
                unsafe {
                    let a = DSPSplitComplex {
                        realp: ir_re.add(k * block),
                        imagp: ir_im.add(k * block),
                    };
                    let b = DSPSplitComplex {
                        realp: ring_re.add(slot * block),
                        imagp: ring_im.add(slot * block),
                    };
                    let c = DSPSplitComplex {
                        realp: acc_re,
                        imagp: acc_im,
                    };
                    let mut d = DSPSplitComplex {
                        realp: acc_re,
                        imagp: acc_im,
                    };
                    vDSP_zvcma(&a, 1, &b, 1, &c, 1, &mut d, 1, block);
                }
            }
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        for k in 0..partitions {
            let slot = if head >= k {
                head - k
            } else {
                head + partitions - k
            };
            for b in 0..block {
                let (xr, xi) = (
                    self.ring_re[slot * block + b],
                    self.ring_im[slot * block + b],
                );
                let (hr, hi) = (self.ir_re[k * block + b], self.ir_im[k * block + b]);
                // `conj(ir) * spectrum` for the pre-conjugated storage,
                // matching the `vDSP_zvcma` form above.
                self.acc_re[b] += xr * hr + xi * hi;
                self.acc_im[b] += -xr * hi + xi * hr;
            }
        }
        self.ring_head = if head + 1 == partitions { 0 } else { head + 1 };
        self.fft_re[..block].copy_from_slice(&self.acc_re);
        self.fft_im[..block].copy_from_slice(&self.acc_im);
        self.fft_re[block] = 0.0;
        self.fft_im[block] = 0.0;
        for b in 1..block {
            self.fft_re[2 * block - b] = self.acc_re[b];
            self.fft_im[2 * block - b] = -self.acc_im[b];
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.fft_zip(true);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        fft(&mut self.fft_re, &mut self.fft_im, true);
        let step = (gains[1] - gains[0]) / block as f32;
        // The transform pair is unnormalized in both directions — the
        // scalar pair, and `vDSP_fft_zip` too (verified on this machine:
        // an impulse spectrum inverse-transforms to N at bin 0, and a
        // forward+inverse roundtrip returns N * x, so neither direction
        // applies a 1/N factor) — so the second half carries a factor of
        // two over a 1/N inverse FFT and this scale is `2 / (2 * block)`
        // on both paths, unchanged.
        let scale = 2.0 / (2 * block) as f32;
        for (i, out) in output.iter_mut().enumerate() {
            *out = self.fft_re[block + i] * scale * (gains[0] + step * i as f32);
        }
    }
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Drop for Convolution {
    fn drop(&mut self) {
        if !self.fft_setup.is_null() {
            // SAFETY: the setup was created by `vDSP_create_fftsetup` in
            // `new`, is owned solely by this `Convolution`, and is used
            // nowhere after the drop.
            unsafe { vDSP_destroy_fftsetup(self.fft_setup) };
            self.fft_setup = std::ptr::null_mut();
        }
    }
}
// SAFETY: `Convolution` is only ever reached through `State`, which
// `register` holds behind an `Arc<Mutex<_>>` and locks before every
// `invoke`. The raw FFT-setup pointer is therefore never accessed
// concurrently, and the setup is used only by the thread holding that
// lock; moving a whole `Convolution` between threads under that
// discipline cannot alias the setup or the split buffers.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe impl Send for Convolution {}
struct Stream {
    client: u64,
    status: u64,
    frames: usize,
    channels: usize,
    convolution: Option<Convolution>,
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
        let ir_floats = field(16)? as usize;
        let ir_ptr = m.read_u64(p + 20).map_err(|_| INVALID)?;
        // A convolution stream that supplies an impulse response must be
        // one this engine can run: mono, a 512- or 1024-frame block, with a
        // readable, bounded, non-empty set of partitions. Refusing here is
        // the honest answer; accepting and then emitting silence or dry
        // audio for a stream the guest asked to be reverberated is not.
        let convolution = if kind == CONVOLUTION && ir_floats > 0 {
            if channels != 1 || !matches!(frames, 512 | 1024) {
                return Err(UNSUPPORTED);
            }
            if ir_floats > MAX_IR_FLOATS {
                return Err(OOM);
            }
            let bytes = ir_floats.checked_mul(4).ok_or(UNSUPPORTED)?;
            span(m, ir_ptr, bytes, "read")?;
            let mut raw = vec![0u8; bytes];
            m.read_bytes(ir_ptr, &mut raw).map_err(|_| INVALID)?;
            let ir: Vec<f32> = raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            Some(Convolution::new(frames, &ir).ok_or(UNSUPPORTED)?)
        } else {
            None
        };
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
                convolution,
            },
        );
        self.next = n;
        Ok(0)
    }
    fn submit(&mut self, m: &mut GuestMemory, h: u64, p: u64, ticket: u64) -> R<u64> {
        let s = self.streams.get_mut(&h).ok_or(INVALID)?;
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
            // A missing input buffer is the one truthful silence: there is
            // no signal to transform. Every stream with input produces
            // output from that input, never a silent success.
            if input != 0 {
                m.read_bytes(input, &mut data).map_err(|_| INVALID)?;
                let gains = [
                    f32::from_bits(m.read_u32(p).map_err(|_| INVALID)?),
                    f32::from_bits(m.read_u32(p + 4).map_err(|_| INVALID)?),
                ];
                if let Some(conv) = s.convolution.as_mut() {
                    let samples: Vec<f32> = data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| f32::from_le_bytes(*b))
                        .collect();
                    // A non-finite sample would poison the spectra ring for
                    // as many blocks as the response has partitions; it is
                    // silence in this block only.
                    let clean: Vec<f32> = samples
                        .iter()
                        .map(|&v| if v.is_finite() { v } else { 0.0 })
                        .collect();
                    let mut out = vec![0.0f32; s.frames];
                    conv.process(&clean, gains, &mut out);
                    for (dst, v) in data.as_chunks_mut::<4>().0.iter_mut().zip(&out) {
                        *dst = v.to_le_bytes();
                    }
                } else {
                    let step = (gains[1] - gains[0]) / s.frames as f32;
                    for (i, sample) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        *sample = (f32::from_le_bytes(*sample)
                            * (gains[0] + step * (i / s.channels) as f32))
                            .to_le_bytes();
                    }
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
    fn f32_at(m: &GuestMemory, p: u64) -> f32 {
        f32::from_bits(m.read_u32(p).unwrap())
    }
    #[test]
    fn non_convolution_stream_passes_input_through_and_wraps_ticket() {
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
        // Command at p+64: gain ramp 0 -> 1, in-place buffer at p+256.
        m.write_u32(p + 68, 1f32.to_bits()).unwrap();
        m.write_u64(p + 72, p + 256).unwrap();
        m.write_u64(p + 80, p + 256).unwrap();
        for i in 0..512 {
            m.write_u32(p + 256 + i * 4, 2f32.to_bits()).unwrap();
        }
        state.submit(&mut m, h, p + 64, 0).unwrap();
        assert_eq!(m.read_u64(status).unwrap(), 0);
        assert_eq!(f32_at(&m, p + 256), 0.0);
        // The ramp is gain(i) = i / frames, so the two last samples are
        // 510/512 and 511/512 of the 2.0 input. (The second offset was
        // written as 2040 for the 511/512 expectation, which asserted the
        // 510th sample against the 511th sample's gain.)
        assert_eq!(f32_at(&m, p + 256 + 2040), 2.0 * (510.0 / 512.0));
        assert_eq!(f32_at(&m, p + 256 + 2044), 2.0 * (511.0 / 512.0));
        assert_eq!(state.deactivate(&mut m, h), Ok(0));
        assert_eq!(state.deactivate(&mut m, h), Err(INVALID));
        assert_eq!(state.disconnect(1), Ok(0));
    }
    fn conv_setup(m: &mut GuestMemory, ir: &[f32], frames: u32) -> (State, u64, u64) {
        let p = m.map_heap_allocation(PROCESS_HEAP, 1024).unwrap();
        let ir_buf = m
            .map_heap_allocation(PROCESS_HEAP, (ir.len() * 4).max(4))
            .unwrap();
        for (i, v) in ir.iter().enumerate() {
            m.write_u32(ir_buf + i as u64 * 4, v.to_bits()).unwrap();
        }
        let mut state = State::default();
        state.clients.insert(1, 1);
        m.write_u32(p, CONVOLUTION).unwrap();
        m.write_u32(p + 8, frames).unwrap();
        m.write_u32(p + 12, 1).unwrap();
        m.write_u32(p + 16, ir.len() as u32).unwrap();
        m.write_u64(p + 20, ir_buf).unwrap();
        state.activate(m, 1, p, p + 32, p + 40).unwrap();
        (
            state,
            m.read_u64(p + 40).unwrap(),
            m.read_u64(p + 32).unwrap(),
        )
    }
    // Expected values are the closed form for a single unit bin at k=4 in
    // the first partition, driven by an impulse: with the 2048-point
    // transform pair the output is the cosine below times the gain ramp.
    fn expected_bin4(i: usize, gains: [f32; 2]) -> f32 {
        let n = (1024 + i) as f32;
        let gain = gains[0] + (gains[1] - gains[0]) * i as f32 / 1024.0;
        2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / 2048.0).cos() * (2.0 / 2048.0) * gain
    }
    #[test]
    fn mono_1024_convolution_applies_the_supplied_response() {
        let mut m = GuestMemory::new();
        let mut ir = vec![0.0f32; 2048];
        ir[2 * 4] = 1.0;
        let (mut state, h, status) = conv_setup(&mut m, &ir, 1024);
        let input = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let output = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let cmd = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        m.write_u32(input, 1f32.to_bits()).unwrap();
        m.write_u32(cmd, 0.25f32.to_bits()).unwrap();
        m.write_u32(cmd + 4, 0.75f32.to_bits()).unwrap();
        m.write_u64(cmd + 8, input).unwrap();
        m.write_u64(cmd + 16, output).unwrap();
        state.submit(&mut m, h, cmd, 0).unwrap();
        assert_eq!(m.read_u64(status).unwrap(), 0x1_0000_0001);
        for i in 0..1024 {
            let got = f32_at(&m, output + i as u64 * 4);
            let want = expected_bin4(i, [0.25, 0.75]);
            assert!((got - want).abs() < 1e-5, "sample {i}: {got} vs {want}");
        }
        assert_eq!(state.deactivate(&mut m, h), Ok(0));
    }
    #[test]
    fn second_partition_delays_the_response_by_one_block() {
        let mut m = GuestMemory::new();
        let mut ir = vec![0.0f32; 4096];
        ir[2048 + 2 * 4] = 1.0;
        let (mut state, h, _status) = conv_setup(&mut m, &ir, 1024);
        let input = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let output = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
        let cmd = m.map_heap_allocation(PROCESS_HEAP, 64).unwrap();
        m.write_u32(cmd, 1f32.to_bits()).unwrap();
        m.write_u32(cmd + 4, 1f32.to_bits()).unwrap();
        m.write_u32(input, 1f32.to_bits()).unwrap();
        m.write_u64(cmd + 8, input).unwrap();
        m.write_u64(cmd + 16, output).unwrap();
        state.submit(&mut m, h, cmd, 0).unwrap();
        for i in 0..1024 {
            assert!(
                f32_at(&m, output + i as u64 * 4).abs() < 1e-6,
                "first block sample {i} must be silent before the delay"
            );
        }
        m.write_u32(input, 0).unwrap();
        state.submit(&mut m, h, cmd, 0).unwrap();
        for i in 0..1024 {
            let got = f32_at(&m, output + i as u64 * 4);
            let want = expected_bin4(i, [1.0, 1.0]);
            assert!((got - want).abs() < 1e-5, "sample {i}: {got} vs {want}");
        }
        assert_eq!(state.deactivate(&mut m, h), Ok(0));
    }
    #[test]
    fn convolution_with_unusable_response_is_refused_at_activation() {
        let mut m = GuestMemory::new();
        let p = m.map_heap_allocation(PROCESS_HEAP, 1024).unwrap();
        let mut state = State::default();
        state.clients.insert(1, 1);
        // Sentinel-only response: no usable partition remains.
        let sentinel = m.map_heap_allocation(PROCESS_HEAP, 8192).unwrap();
        m.write_u32(sentinel, IR_SENTINEL).unwrap();
        m.write_u32(p, CONVOLUTION).unwrap();
        m.write_u32(p + 8, 1024).unwrap();
        m.write_u32(p + 12, 1).unwrap();
        m.write_u32(p + 16, 2048).unwrap();
        m.write_u64(p + 20, sentinel).unwrap();
        assert_eq!(
            state.activate(&mut m, 1, p, p + 32, p + 40),
            Err(UNSUPPORTED)
        );
        // Stereo convolution with a supplied response cannot be run here.
        m.write_u32(sentinel, 1f32.to_bits()).unwrap();
        m.write_u32(p + 12, 2).unwrap();
        assert_eq!(
            state.activate(&mut m, 1, p, p + 32, p + 40),
            Err(UNSUPPORTED)
        );
        // Null response pointer with a nonzero length is invalid.
        m.write_u32(p + 12, 1).unwrap();
        m.write_u64(p + 20, 0).unwrap();
        assert_eq!(state.activate(&mut m, 1, p, p + 32, p + 40), Err(INVALID));
    }
}
