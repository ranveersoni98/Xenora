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
