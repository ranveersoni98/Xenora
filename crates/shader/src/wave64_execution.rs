// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_FIRST_LIGHT_V13: bounded reference semantics for native Wave64.
//! This is a compiler/conformance building block; it is NOT a complete guest
//! ISA interpreter, shader compiler, or Metal command encoder.
use super::native_wave64::Mask64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    ExecZero,
    ExecNonzero,
    VccZero,
    VccNonzero,
    SccZero,
    SccNonzero,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    parent: Mask64,
    alternate: Mask64,
    in_else: bool,
}
#[derive(Clone, Debug)]
pub struct Execution {
    pub exec: Mask64,
    pub vcc: Mask64,
    pub scc: bool,
    regions: Vec<Region>,
    lds: Vec<u32>,
}
impl Execution {
    pub fn new(lds_bytes: usize) -> Result<Self, &'static str> {
        if lds_bytes > 65536 || lds_bytes % 4 != 0 {
            return Err("LDS size");
        }
        Ok(Self {
            exec: Mask64::FULL,
            vcc: Mask64(0),
            scc: false,
            regions: Vec::new(),
            lds: vec![0; lds_bytes / 4],
        })
    }
    pub fn condition(&self, c: Condition) -> bool {
        match c {
            Condition::ExecZero => self.exec.0 == 0,
            Condition::ExecNonzero => self.exec.0 != 0,
            Condition::VccZero => self.vcc.0 == 0,
            Condition::VccNonzero => self.vcc.0 != 0,
            Condition::SccZero => !self.scc,
            Condition::SccNonzero => self.scc,
        }
    }
    pub fn compare(&mut self, predicates: &[bool; 64]) {
        self.vcc = Mask64(predicates.iter().enumerate().fold(0, |m, (i, p)| {
            if *p && self.exec.active(i) {
                m | (1u64 << i)
            } else {
                m
            }
        }));
    }
    pub fn save_exec_and(&mut self, mask: Mask64) -> Mask64 {
        let old = self.exec;
        self.exec = Mask64(old.0 & mask.0);
        self.scc = self.exec.0 != 0;
        old
    }
    pub fn restore_exec(&mut self, saved: Mask64) {
        self.exec = saved;
    }
    /// Structured reconvergence for explicit compiler regions only. Do not
    /// apply this automatically to arbitrary guest branches.
    pub fn enter_if(&mut self, predicate: Mask64) -> Result<(), &'static str> {
        if self.regions.len() >= 64 {
            return Err("region stack overflow");
        }
        let parent = self.exec;
        self.regions.push(Region {
            parent,
            alternate: Mask64(parent.0 & !predicate.0),
            in_else: false,
        });
        self.exec = Mask64(parent.0 & predicate.0);
        Ok(())
    }
    pub fn enter_else(&mut self) -> Result<(), &'static str> {
        let r = self.regions.last_mut().ok_or("else without if")?;
        if r.in_else {
            return Err("duplicate else");
        }
        r.in_else = true;
        self.exec = r.alternate;
        Ok(())
    }
    pub fn end_if(&mut self) -> Result<(), &'static str> {
        self.exec = self.regions.pop().ok_or("end without if")?.parent;
        Ok(())
    }
    pub fn write_masked(&self, dst: &mut [u32; 64], value: &[u32; 64]) {
        for i in 0..64 {
            if self.exec.active(i) {
                dst[i] = value[i];
            }
        }
    }
    fn word(&self, address: u32) -> Result<usize, &'static str> {
        let i = (address / 4) as usize;
        if address % 4 != 0 || i >= self.lds.len() {
            Err("LDS address")
        } else {
            Ok(i)
        }
    }
    /// LDS stores reject conflicting active lanes rather than invent a race
    /// winner. Validate all lanes before committing any memory write.
    pub fn lds_write(
        &mut self,
        addresses: &[u32; 64],
        values: &[u32; 64],
    ) -> Result<(), &'static str> {
        let mut pending = Vec::<(usize, u32)>::new();
        for i in 0..64 {
            if self.exec.active(i) {
                let word = self.word(addresses[i])?;
                if let Some((_, old)) = pending.iter().find(|(w, _)| *w == word) {
                    if *old != values[i] {
                        return Err("conflicting LDS writes");
                    }
                } else {
                    pending.push((word, values[i]));
                }
            }
        }
        for (i, v) in pending {
            self.lds[i] = v;
        }
        Ok(())
    }
    pub fn lds_read(
        &self,
        addresses: &[u32; 64],
        old: &[u32; 64],
    ) -> Result<[u32; 64], &'static str> {
        let mut out = *old;
        for i in 0..64 {
            if self.exec.active(i) {
                out[i] = self.lds[self.word(addresses[i])?];
            }
        }
        Ok(out)
    }
    /// Explicit DPP quad permutation with checked masks. This covers only the
    /// quad-permute operation, not row shifts or arbitrary DPP16 encodings.
    pub fn quad_permute(
        &self,
        values: &[u32; 64],
        old: &[u32; 64],
        selectors: [u8; 4],
        row_mask: u8,
        bank_mask: u8,
        bound_zero: bool,
    ) -> Result<[u32; 64], &'static str> {
        if selectors.iter().any(|&v| v > 3) || row_mask > 15 || bank_mask > 15 {
            return Err("DPP control");
        }
        let mut out = *old;
        for i in 0..64 {
            if self.exec.active(i)
                && row_mask & (1 << (i / 16)) != 0
                && bank_mask & (1 << (i % 4)) != 0
            {
                let j = (i & !3) | usize::from(selectors[i % 4]);
                if self.exec.active(j) {
                    out[i] = values[j];
                } else if bound_zero {
                    out[i] = 0;
                }
            }
        }
        Ok(out)
    }
    /// EXEC-masked 64-lane lane exchange. An active destination lane reads
    /// `values[selectors[lane] & 63]`; the source may be in either 32-lane
    /// half. An inactive destination keeps `old`. A 32-lane fallback must
    /// provide the cross-half read through synchronized threadgroup memory,
    /// never by truncating the selector to the destination's own half.
    pub fn exchange(
        &self,
        values: &[u32; 64],
        selectors: &[u32; 64],
        old: &[u32; 64],
    ) -> [u32; 64] {
        let mut out = *old;
        for i in 0..64 {
            if self.exec.active(i) {
                out[i] = values[(selectors[i] & 63) as usize];
            }
        }
        out
    }
}
/// GFX10 wait-count fields. Preserve nonzero counters instead of treating every
/// wait as a complete drain. The command scheduler must implement these limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitCounts {
    pub vm: u8,
    pub exp: u8,
    pub lgkm: u8,
}
pub fn wait_counts(word: u32) -> Option<WaitCounts> {
    if word & 0xffff0000 != 0xbf8c0000 || word & 0x80 != 0 {
        return None;
    }
    Some(WaitCounts {
        vm: ((word & 15) | ((word >> 10) & 48)) as u8,
        exp: ((word >> 4) & 7) as u8,
        lgkm: ((word >> 8) & 63) as u8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phoenix_v13_exec_nested_reconvergence() {
        let mut w = Execution::new(256).unwrap();
        w.enter_if(Mask64(0xffff_ffff)).unwrap();
        w.enter_if(Mask64(3)).unwrap();
        assert_eq!(w.exec.0, 3);
        w.enter_else().unwrap();
        assert_eq!(w.exec.0, 0xffff_fffc);
        w.end_if().unwrap();
        w.enter_else().unwrap();
        assert_eq!(w.exec.0, 0xffff_ffff_0000_0000);
        w.end_if().unwrap();
        assert_eq!(w.exec, Mask64::FULL);
        assert!(w.end_if().is_err());
        let saved = w.save_exec_and(Mask64(0));
        assert!(w.condition(Condition::ExecZero));
        assert!(w.condition(Condition::SccZero));
        w.restore_exec(saved);
        w.compare(&std::array::from_fn(|i| i == 63));
        assert_eq!(w.vcc.0, 1u64 << 63);
    }
    #[test]
    fn phoenix_v13_lds_and_quad() {
        let mut w = Execution::new(256).unwrap();
        let a = std::array::from_fn(|i| i as u32 * 4);
        let v = std::array::from_fn(|i| i as u32 + 100);
        w.lds_write(&a, &v).unwrap();
        assert_eq!(w.lds_read(&a, &[0; 64]).unwrap(), v);
        let mut bad = a;
        bad[63] = 256;
        assert!(w.lds_write(&bad, &[0; 64]).is_err());
        assert_eq!(w.lds_read(&a, &[0; 64]).unwrap(), v);
        assert!(w.lds_write(&[0; 64], &v).is_err());
        let p = w
            .quad_permute(&v, &[999; 64], [3, 2, 1, 0], 15, 15, false)
            .unwrap();
        assert_eq!(p[32], 135);
        assert_eq!(p[63], 160);
        w.exec = Mask64(1);
        assert_eq!(
            w.quad_permute(&v, &[999; 64], [3, 2, 1, 0], 15, 15, true)
                .unwrap()[0],
            0
        );
    }
    #[test]
    fn phoenix_v15_cross_half_exchange_reduction() {
        let values: [u32; 64] = std::array::from_fn(|i| (i as u32).wrapping_mul(0x9e37_79b1) | 1);
        for exec in [
            u64::MAX,
            0x0000_0000_ffff_ffff,
            0xffff_ffff_0000_0000,
            0x5555_5555_aaaa_aaaa,
            0x8000_0001_0000_0001,
            0,
        ] {
            let mut wave = Execution::new(0).unwrap();
            wave.exec = Mask64(exec);
            // Reference 64-lane reduction: a plain fold over active lanes.
            let expected = (0..64)
                .filter(|&i| exec & (1u64 << i) != 0)
                .fold(0u32, |acc, i| acc.wrapping_add(values[i]));
            // 32-lane execution: each half runs a five-stage Wave32 butterfly
            // over its own 32 lanes; only the half totals cross the boundary.
            let half_sum = |half: usize| {
                let base = half * 32;
                let mut v = [0u32; 32];
                for l in 0..32 {
                    if exec & (1u64 << (base + l)) != 0 {
                        v[l] = values[base + l];
                    }
                }
                for stage in 0..5 {
                    let old = v;
                    for l in 0..32 {
                        v[l] = old[l].wrapping_add(old[l ^ (1 << stage)]);
                    }
                }
                v[0]
            };
            let (low, high) = (half_sum(0), half_sum(1));
            assert_eq!(
                low.wrapping_add(high),
                expected,
                "paired halves {exec:#018x}"
            );
            // Stages 0..4 stay inside a half; stage 5 is the cross-half read.
            for stage in 0..5 {
                assert!((0..64).all(|i| (i ^ (1 << stage)) / 32 == i / 32));
            }
            // The same reduction through the 64-lane exchange. A convergent
            // reduction runs with full EXEC and zeroes inactive inputs.
            let full = Execution {
                exec: Mask64::FULL,
                ..wave
            };
            let mut v: [u32; 64] = std::array::from_fn(|i| {
                if exec & (1u64 << i) != 0 {
                    values[i]
                } else {
                    0
                }
            });
            for stage in 0..6 {
                let selectors: [u32; 64] = std::array::from_fn(|i| (i as u32) ^ (1 << stage));
                let other = full.exchange(&v, &selectors, &v);
                for l in 0..64 {
                    v[l] = v[l].wrapping_add(other[l]);
                }
            }
            for i in 0..64 {
                if exec & (1u64 << i) != 0 {
                    assert_eq!(v[i], expected, "exchange reduction lane {i} {exec:#018x}");
                }
            }
            // Dropping the cross-half stage leaves each half with only its own
            // total: the in-half fallback is wrong whenever both halves
            // contribute.
            let mut in_half: [u32; 64] = std::array::from_fn(|i| {
                if exec & (1u64 << i) != 0 {
                    values[i]
                } else {
                    0
                }
            });
            for stage in 0..5 {
                let selectors: [u32; 64] = std::array::from_fn(|i| (i as u32) ^ (1 << stage));
                let other = full.exchange(&in_half, &selectors, &in_half);
                for l in 0..64 {
                    in_half[l] = in_half[l].wrapping_add(other[l]);
                }
            }
            assert_eq!(in_half[0], low);
            assert_eq!(in_half[32], high);
            if high != 0 {
                assert_ne!(in_half[0], expected, "in-half fallback {exec:#018x}");
            }
        }
    }
    #[test]
    fn phoenix_v13_wait_counts() {
        assert_eq!(
            wait_counts(0xbf8c3f71),
            Some(WaitCounts {
                vm: 1,
                exp: 7,
                lgkm: 63
            })
        );
        assert_eq!(
            wait_counts(0xbf8cc07f),
            Some(WaitCounts {
                vm: 63,
                exp: 7,
                lgkm: 0
            })
        );
        assert!(wait_counts(0xbf8c0080).is_none());
    }
}

/// Track a structured loop's participating lanes. Breaks remain masked until
/// the loop exits; continue lanes are restored only at the next iteration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopMask {
    parent: Mask64,
    live: Mask64,
    continuing: Mask64,
    iterations: u32,
    limit: u32,
}
impl LoopMask {
    pub fn new(parent: Mask64, limit: u32) -> Result<Self, &'static str> {
        if limit == 0 {
            return Err("loop limit");
        }
        Ok(Self {
            parent,
            live: parent,
            continuing: Mask64(0),
            iterations: 0,
            limit,
        })
    }
    pub fn begin(&mut self, predicate: Mask64) -> Result<Mask64, &'static str> {
        let live = self.live.0 & predicate.0;
        if live != 0 && self.iterations == self.limit {
            return Err("loop iteration budget");
        }
        self.live = Mask64(live);
        self.continuing = Mask64(0);
        if live != 0 {
            self.iterations += 1;
        }
        Ok(self.live)
    }
    pub fn break_lanes(&mut self, lanes: Mask64) -> Mask64 {
        self.live.0 &= !lanes.0;
        self.continuing.0 &= self.live.0;
        Mask64(self.live.0 & !self.continuing.0)
    }
    pub fn continue_lanes(&mut self, lanes: Mask64) -> Mask64 {
        self.continuing.0 |= lanes.0 & self.live.0;
        Mask64(self.live.0 & !self.continuing.0)
    }
    pub fn finish(self) -> Mask64 {
        self.parent
    }
}
#[cfg(test)]
#[test]
fn phoenix_v15_loop_masks() {
    let mut l = LoopMask::new(Mask64(15), 2).unwrap();
    assert_eq!(l.begin(Mask64(15)).unwrap(), Mask64(15));
    assert_eq!(l.continue_lanes(Mask64(1)), Mask64(14));
    assert_eq!(l.break_lanes(Mask64(2)), Mask64(12));
    assert_eq!(l.begin(Mask64(15)).unwrap(), Mask64(13));
    assert!(l.begin(Mask64(15)).is_err());
    assert_eq!(l.finish(), Mask64(15));
}

// PHOENIX_FIRST_LIGHT_V15
