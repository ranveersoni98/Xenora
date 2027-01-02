// SPDX-License-Identifier: GPL-3.0-or-later
//! Straight-line SSA builder. The only memory effects are the input word
//! read and final output update. Do not CSE memory operations or FP casts
//! across future blocks without a dominance and alias analysis.
use std::collections::{BTreeMap, HashMap};
use xenora_decoder::VectorUnary as U;
use xenora_decoder::{VectorBinary as B, VectorTernary as T};

pub(super) fn supports_unary(kind: U) -> bool {
    matches!(
        kind,
        U::Not
            | U::SatPackU8I16
            | U::ConvertF32ToI32
            | U::ConvertF32ToU32
            | U::ReverseBits
            | U::FindHighUnsigned
            | U::FindHighSigned
            | U::FindLow
            | U::ConvertI32ToF32
            | U::ConvertU32ToF32
            | U::ConvertUbyte0ToF32
            | U::ConvertUbyte1ToF32
            | U::ConvertUbyte2ToF32
            | U::ConvertUbyte3ToF32
    )
}

pub(super) fn supports_binary(kind: B) -> bool {
    super::opcode(kind).is_some()
        || matches!(
            kind,
            B::MinSigned
                | B::PackB32F16
                | B::MinF16
                | B::MaxF16
                | B::MaxSigned
                | B::MinUnsigned
                | B::MaxUnsigned
                | B::Mul24Signed
                | B::Mul24Unsigned
                | B::MulHi24Signed
                | B::MulHi24Unsigned
                | B::MulHiSigned
                | B::MulHiUnsigned
                | B::Xnor
                | B::AddF32
                | B::SubF32
                | B::MulF32
        )
}

pub(super) fn supports_ternary(kind: T) -> bool {
    matches!(
        kind,
        T::BfeU32
            | T::BfeI32
            | T::BfiB32
            | T::LshlAddU32
            | T::AddLshlU32
            | T::Add3U32
            | T::LshlOrB32
            | T::AndOrB32
            | T::Or3B32
            | T::AlignBitB32
            | T::AlignByteB32
            | T::Min3I32
            | T::Min3U32
            | T::Max3I32
            | T::Max3U32
            | T::Med3I32
            | T::Med3U32
    )
}

struct Record {
    code: u64,
    args: Vec<u64>,
    refs: &'static [usize],
}

pub(crate) struct Body<'a> {
    records: Vec<Record>,
    next: u64,
    constants: &'a BTreeMap<u32, u64>,
    pure: HashMap<[u64; 4], u64>,
}

impl<'a> Body<'a> {
    pub fn new(next: u64, constants: &'a BTreeMap<u32, u64>) -> Self {
        Self {
            records: Vec::new(),
            next,
            constants,
            pure: HashMap::new(),
        }
    }

    pub fn emit(&mut self, code: u64, args: Vec<u64>, refs: &'static [usize]) -> u64 {
        let id = self.next;
        // Intern absolute IDs before converting to LLVM relative references.
        if matches!(code, 2 | 3 | 28 | 29) {
            let key = [code, args[0], args[1], args[2]];
            if let Some(&old) = self.pure.get(&key) {
                return old;
            }
            self.pure.insert(key, id);
        }
        self.records.push(Record { code, args, refs });
        self.next += u64::from(!matches!(code, 10 | 44));
        id
    }

    /// Iterative postorder schedules each definition immediately before its
    /// first consumer's subtree closes. Start at the single store or return so
    /// identities exposed during lowering cannot leave unused reads behind.
    /// The two buffers are disjoint and all preceding instructions are pure
    /// or nonvolatile loads. No scheduling across control or memory effects.
    pub fn schedule(mut self) -> Vec<(u64, Vec<u64>)> {
        let count = self.records.len();
        debug_assert!(matches!(self.records.last().map(|r| r.code), Some(10 | 44)));
        let base = self.next + 1 - count as u64;
        let mut ids = vec![0; count];
        let mut result: Vec<(u64, Vec<u64>)> = Vec::with_capacity(count);
        let mut last_load = 0;
        let mut work = vec![(count - 1, false)];
        while let Some((i, ready)) = work.pop() {
            if ids[i] != 0 {
                continue;
            }
            let record = &mut self.records[i];
            if !ready {
                work.push((i, true));
                for &slot in record.refs {
                    if let Some(index) = record.args[slot].checked_sub(base) {
                        work.push((index as usize, false));
                    }
                }
                continue;
            }
            // Recreate the cheap grid-index extension at a later GEP if
            // keeping its 64-bit value live would span a device load. The
            // grid index itself is already available as a kernel argument.
            if record.code == 43 {
                let index = (record.args[3] - base) as usize;
                let old = ids[index];
                if old < last_load {
                    let (code, args) = &result[(old - base) as usize];
                    if *code == 3 && args[1..] == [2, 1] {
                        let new = base + result.len() as u64;
                        result.push((3, vec![args[0] + new - old, 2, 1]));
                        ids[index] = new;
                    }
                }
            }
            let id = base + result.len() as u64;
            if record.code == 20 {
                last_load = id;
            }
            for &slot in record.refs {
                let val = record.args[slot];
                let operand = if val < base {
                    val
                } else {
                    ids[(val - base) as usize]
                };
                record.args[slot] = id - operand;
            }
            ids[i] = id;
            result.push((record.code, std::mem::take(&mut record.args)));
        }
        result
    }

    fn c(&self, n: u32) -> u64 {
        self.constants[&n]
    }
    fn bin(&mut self, code: u64, a: u64, b: u64) -> u64 {
        self.emit(2, vec![a, b, code], &[0, 1])
    }
    fn cast(&mut self, a: u64, ty: u64, op: u64) -> u64 {
        self.emit(3, vec![a, ty, op], &[0])
    }
    fn select(&mut self, pred: u64, a: u64, b: u64, yes: u64, no: u64) -> u64 {
        if yes == no {
            return yes;
        }
        let cond = self.emit(28, vec![a, b, pred], &[0, 1]);
        self.emit(29, vec![yes, no, cond], &[0, 1, 2])
    }
    fn extreme(&mut self, a: u64, b: u64, signed: bool, max: bool) -> u64 {
        // LLVM ICMP_UGT/ULT and ICMP_SGT/SLT.
        let pred = if signed { 38 } else { 34 } + if max { 0 } else { 2 };
        self.select(pred, a, b, a, b)
    }
    fn count(&mut self, a: u64) -> u64 {
        self.bin(10, a, self.c(31))
    }
    fn shift(&mut self, code: u64, a: u64, b: u64) -> u64 {
        let n = self.count(b);
        self.bin(code, a, n)
    }
    pub fn invert(&mut self, a: u64) -> u64 {
        self.bin(12, a, self.c(u32::MAX))
    }

    pub fn merge(&mut self, index: u64, mask: u32, yes: u64, no: u64) -> u64 {
        let shifted = self.shift(8, self.c(mask), index);
        let bit = self.bin(10, shifted, self.c(1));
        self.select(32, bit, self.c(1), yes, no)
    }

    pub fn unary(&mut self, kind: U, a: u64) -> Option<u64> {
        Some(match kind {
            U::Not => self.invert(a),
            U::SatPackU8I16 => {
                let low = self.bin(7, a, self.c(16));
                let [lo, hi] = [low, a].map(|v| {
                    let signed = self.bin(9, v, self.c(16));
                    let lower = self.extreme(signed, self.c(0xffffff80), true, true);
                    let byte = self.extreme(lower, self.c(127), true, false);
                    self.bin(10, byte, self.c(255))
                });
                let high = self.bin(7, hi, self.c(8));
                self.bin(11, lo, high)
            }
            U::ConvertF32ToI32 | U::ConvertF32ToU32 => {
                // Restrict the cast's input first: LLVM float-to-integer
                // conversion outside the destination range produces poison.
                let signed = kind == U::ConvertF32ToI32;
                let mag = self.bin(10, a, self.c(0x7fffffff));
                let (bound, min, max) = if signed {
                    (0x4f000000, 0x80000000, 0x7fffffff)
                } else {
                    (0x4f800000, 0, u32::MAX)
                };
                let key = if signed { mag } else { a };
                let safe = self.select(36, key, self.c(bound), a, self.c(0));
                let f = self.cast(safe, 9, 11);
                let integer = self.cast(f, 1, if signed { 4 } else { 3 });
                let limit = self.select(40, a, self.c(0), self.c(min), self.c(max));
                let result = self.select(36, key, self.c(bound), integer, limit);
                self.select(34, mag, self.c(0x7f800000), self.c(0), result)
            }
            U::ReverseBits => {
                let mut x = a;
                for (n, mask) in [
                    (1, 0x55555555),
                    (2, 0x33333333),
                    (4, 0x0f0f0f0f),
                    (8, 0x00ff00ff),
                    (16, 0xffff),
                ] {
                    let low = self.bin(10, x, self.c(mask));
                    let upper = self.bin(7, low, self.c(n));
                    let high = self.bin(8, x, self.c(n));
                    let lower = self.bin(10, high, self.c(mask));
                    x = self.bin(11, upper, lower);
                }
                x
            }
            U::FindHighSigned | U::FindHighUnsigned | U::FindLow => {
                let mut x = match kind {
                    U::FindHighSigned => {
                        let sign = self.bin(9, a, self.c(31));
                        self.bin(12, a, sign)
                    }
                    U::FindLow => {
                        let neg = self.bin(1, self.c(0), a);
                        self.bin(10, a, neg)
                    }
                    _ => a,
                };
                let original = x;
                let mut position = self.c(0);
                for n in [16, 8, 4, 2, 1] {
                    let high = self.bin(8, x, self.c(n));
                    let advance = self.bin(0, position, self.c(n));
                    position = self.select(32, high, self.c(0), position, advance);
                    x = self.select(32, high, self.c(0), x, high);
                }
                if kind != U::FindLow {
                    position = self.bin(1, self.c(31), position);
                }
                self.select(32, original, self.c(0), self.c(u32::MAX), position)
            }
            U::ConvertI32ToF32
            | U::ConvertU32ToF32
            | U::ConvertUbyte0ToF32
            | U::ConvertUbyte1ToF32
            | U::ConvertUbyte2ToF32
            | U::ConvertUbyte3ToF32 => {
                let shift = match kind {
                    U::ConvertUbyte0ToF32 => Some(0),
                    U::ConvertUbyte1ToF32 => Some(8),
                    U::ConvertUbyte2ToF32 => Some(16),
                    U::ConvertUbyte3ToF32 => Some(24),
                    _ => None,
                };
                let word = if let Some(n) = shift {
                    let high = self.bin(8, a, self.c(n));
                    self.bin(10, high, self.c(255))
                } else {
                    a
                };
                let f = self.cast(word, 9, if kind == U::ConvertI32ToF32 { 6 } else { 5 });
                self.cast(f, 1, 11)
            }
            _ => return None,
        })
    }

    /// All narrowing sites are guest conversions. No intermediate arithmetic
    /// is demoted. Handle NaN payloads explicitly and never convert infinity
    /// or NaN directly to integer (LLVM would yield poison).
    pub fn half(&mut self, kind: U, a: u64) -> Option<u64> {
        if matches!(
            kind,
            U::ConvertF32ToF16 | U::ConvertI16ToF16 | U::ConvertU16ToF16
        ) {
            let f = if kind == U::ConvertF32ToF16 {
                self.cast(a, 9, 11)
            } else {
                let low = self.cast(a, 8, 0);
                self.cast(low, 9, if kind == U::ConvertI16ToF16 { 6 } else { 5 })
            };
            let h = self.cast(f, 10, 7);
            let bits = self.cast(h, 8, 11);
            let result = self.cast(bits, 1, 1);
            return Some(if kind == U::ConvertF32ToF16 {
                let mag = self.bin(10, a, self.c(0x7fffffff));
                self.select(34, mag, self.c(0x7f800000), self.c(0x7e00), result)
            } else {
                result
            });
        }
        let low = self.cast(a, 8, 0);
        let h = self.cast(low, 10, 11);
        let f = self.cast(h, 9, 8);
        let mag = self.bin(10, a, self.c(0x7fff));
        let sign = self.bin(10, a, self.c(0x8000));
        if kind == U::ConvertF16ToF32 {
            let value = self.cast(f, 1, 11);
            let high = self.bin(7, sign, self.c(16));
            let payload = self.bin(7, mag, self.c(13));
            let exponent = self.bin(11, payload, self.c(0x7f800000));
            let special = self.bin(11, high, exponent);
            return Some(self.select(36, mag, self.c(0x7c00), value, special));
        }
        if !matches!(kind, U::ConvertF16ToU16 | U::ConvertF16ToI16) {
            return None;
        }
        // A finite half always fits i32. Substitute zero before fptosi for
        // both infinities and NaNs, then apply the guest saturation rules.
        let raw = self.cast(f, 1, 11);
        let safe = self.select(36, mag, self.c(0x7c00), raw, self.c(0));
        let finite = self.cast(safe, 9, 11);
        let integer = self.cast(finite, 1, 4);
        let (min, max) = if kind == U::ConvertF16ToU16 {
            (0, 65535)
        } else {
            (0xffff8000, 32767)
        };
        let lower = self.extreme(integer, self.c(min), true, true);
        let bounded = self.extreme(lower, self.c(max), true, false);
        let limit = self.select(32, sign, self.c(0), self.c(max), self.c(min));
        let result = self.select(32, mag, self.c(0x7c00), limit, bounded);
        Some(self.bin(10, result, self.c(65535)))
    }

    pub fn canonical_half(&mut self, word: u64) -> u64 {
        let low = self.bin(10, word, self.c(65535));
        let mag = self.bin(10, word, self.c(0x7fff));
        self.select(34, mag, self.c(0x7c00), self.c(0x7e00), low)
    }

    pub fn binary(&mut self, kind: B, a: u64, b: u64) -> Option<u64> {
        if let Some(code) = super::opcode(kind) {
            // Integer identities only. FP flags and NaN/zero signs are observable.
            return Some(match code {
                7..=9 => self.shift(code, a, b),
                0 | 1 | 11 | 12 if b == self.c(0) => a,
                2 if b == self.c(1) => a,
                10 | 11 if a == b => a,
                1 | 12 if a == b => self.c(0),
                10 if b == self.c(u32::MAX) => a,
                _ => self.bin(code, a, b),
            });
        }
        Some(match kind {
            B::PackB32F16 => {
                let lo = self.bin(10, a, self.c(65535));
                let hi = self.bin(7, b, self.c(16));
                self.bin(11, lo, hi)
            }
            B::MinF16 | B::MaxF16 => {
                // Flip the sign bit on positives and complement negatives.
                // Unsigned ordering then puts -0 directly before +0.
                let [(x, kx, mx), (y, ky, my)] = [a, b].map(|v| {
                    let bits = self.bin(10, v, self.c(65535));
                    let mag = self.bin(10, v, self.c(0x7fff));
                    let mask = self.select(34, bits, self.c(0x7fff), self.c(65535), self.c(0x8000));
                    (bits, self.bin(12, bits, mask), mag)
                });
                let chosen = self.select(if kind == B::MinF16 { 36 } else { 34 }, kx, ky, x, y);
                let largest = self.extreme(mx, my, false, true);
                self.select(34, largest, self.c(0x7c00), self.c(0x7e00), chosen)
            }
            B::MinSigned | B::MaxSigned | B::MinUnsigned | B::MaxUnsigned => self.extreme(
                a,
                b,
                matches!(kind, B::MinSigned | B::MaxSigned),
                matches!(kind, B::MaxSigned | B::MaxUnsigned),
            ),
            B::Xnor => {
                let xor = self.bin(12, a, b);
                self.invert(xor)
            }
            B::Mul24Signed
            | B::Mul24Unsigned
            | B::MulHi24Signed
            | B::MulHi24Unsigned
            | B::MulHiSigned
            | B::MulHiUnsigned => {
                let signed = matches!(kind, B::Mul24Signed | B::MulHi24Signed | B::MulHiSigned);
                let [a, b] = [a, b].map(|x| {
                    if matches!(kind, B::MulHiSigned | B::MulHiUnsigned) {
                        x
                    } else if signed {
                        let high = self.bin(7, x, self.c(8));
                        self.bin(9, high, self.c(8))
                    } else {
                        self.bin(10, x, self.c(0xffffff))
                    }
                });
                if matches!(kind, B::Mul24Signed | B::Mul24Unsigned) {
                    self.bin(2, a, b)
                } else {
                    let [x, y] = [a, b].map(|v| self.cast(v, 2, if signed { 2 } else { 1 }));
                    let product = self.bin(2, x, y);
                    let count = self.cast(self.c(32), 2, 1);
                    let hi = self.bin(8, product, count);
                    self.cast(hi, 1, 0)
                }
            }
            B::AddF32 | B::SubF32 | B::MulF32 => {
                let code = match kind {
                    B::AddF32 => 0,
                    B::SubF32 => 1,
                    _ => 2,
                };
                let [x, y] = [a, b].map(|v| self.cast(v, 9, 11));
                let result = self.bin(code, x, y);
                self.cast(result, 1, 11)
            }
            _ => return None,
        })
    }

    pub fn ternary(&mut self, kind: T, a: u64, b: u64, c: u64) -> Option<u64> {
        Some(match kind {
            T::BfeU32 | T::BfeI32 => {
                let signed = kind == T::BfeI32;
                let start = self.shift(if signed { 9 } else { 8 }, a, b);
                let end = self.shift(7, self.c(1), c);
                let mask = self.bin(1, end, self.c(1));
                let field = self.bin(10, start, mask);
                if signed {
                    // (mask+1)/2 is zero for a zero-width field.
                    let sign = self.bin(8, end, self.c(1));
                    let biased = self.bin(12, field, sign);
                    self.bin(1, biased, sign)
                } else {
                    field
                }
            }
            T::BfiB32 => {
                let diff = self.bin(12, b, c);
                let change = self.bin(10, diff, a);
                self.bin(12, change, c)
            }
            T::Add3U32 | T::AddLshlU32 | T::AndOrB32 | T::Or3B32 | T::LshlAddU32 | T::LshlOrB32 => {
                let x = match kind {
                    T::AndOrB32 => self.bin(10, a, b),
                    T::Or3B32 => self.bin(11, a, b),
                    T::LshlAddU32 | T::LshlOrB32 => self.shift(7, a, b),
                    _ => self.bin(0, a, b),
                };
                match kind {
                    T::AddLshlU32 => self.shift(7, x, c),
                    T::Add3U32 | T::LshlAddU32 => self.bin(0, x, c),
                    _ => self.bin(11, x, c),
                }
            }
            T::AlignBitB32 | T::AlignByteB32 => {
                let [hi, lo, width] = [a, b, self.c(32)].map(|v| self.cast(v, 2, 1));
                let high = self.bin(7, hi, width);
                let pair = self.bin(11, high, lo);
                let count = self.count(c);
                let bytes = kind == T::AlignByteB32;
                let shift = if bytes {
                    let low = self.bin(10, count, self.c(7));
                    self.bin(7, low, self.c(3))
                } else {
                    count
                };
                let amount = self.cast(shift, 2, 1);
                let shifted = self.bin(8, pair, amount);
                let result = self.cast(shifted, 1, 0);
                if bytes {
                    self.select(36, count, self.c(8), result, self.c(0))
                } else {
                    result
                }
            }
            T::Min3I32 | T::Max3I32 | T::Med3I32 | T::Min3U32 | T::Max3U32 | T::Med3U32 => {
                let signed = matches!(kind, T::Min3I32 | T::Max3I32 | T::Med3I32);
                let max = matches!(kind, T::Max3I32 | T::Max3U32);
                let first = self.extreme(a, b, signed, max);
                if matches!(kind, T::Med3I32 | T::Med3U32) {
                    let upper = self.extreme(a, b, signed, true);
                    let clamped = self.extreme(upper, c, signed, false);
                    self.extreme(first, clamped, signed, true)
                } else {
                    self.extreme(first, c, signed, max)
                }
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interpret the scheduled, relative LLVM records. Reject unsafe casts
    /// even when a subsequent select would discard the result.
    fn evaluator(
        build: impl FnOnce(&mut Body<'_>, u64, u64) -> u64,
    ) -> impl FnMut(u32, u32) -> u32 {
        let mut values = vec![
            0,
            1,
            8,
            16,
            127,
            255,
            65535,
            0x7fff,
            0x8000,
            0x7c00,
            0x7e00,
            0xffffff80,
            0x7fffffff,
            0x80000000,
            0x4f000000,
            0x4f800000,
            0x7f800000,
            u32::MAX,
        ];
        let constants = values
            .iter()
            .enumerate()
            .map(|(i, &v)| (v, i as u64))
            .collect();
        let a = values.len() as u64;
        let mut body = Body::new(a + 2, &constants);
        let word = build(&mut body, a, a + 1);
        body.emit(44, vec![0, word, 3, 0], &[0, 1]);
        let records = body.schedule();
        move |x, y| {
            values.truncate(a as usize);
            values.extend([x, y]);
            for (code, args) in &records {
                let get = |i: usize| values[values.len() - args[i] as usize];
                let x = get(0);
                let v = match (*code, args[2]) {
                    (2, 7) => x << get(1),
                    (2, 9) => ((x as i32) >> get(1)) as u32,
                    (2, 10) => x & get(1),
                    (2, 11) => x | get(1),
                    (2, 12) => x ^ get(1),
                    (3, 11) => x,
                    (3, 3) => {
                        let f = f32::from_bits(x);
                        assert!((0.0..4294967296.0).contains(&f));
                        f as u32
                    }
                    (3, 4) => {
                        let f = f32::from_bits(x);
                        assert!((-2147483648.0..2147483648.0).contains(&f));
                        f as i32 as u32
                    }
                    (28, 34) => u32::from(x > get(1)),
                    (28, 36) => u32::from(x < get(1)),
                    (28, 38) => u32::from(x as i32 > get(1) as i32),
                    (28, 40) => u32::from((x as i32) < get(1) as i32),
                    (29, _) => {
                        if get(2) != 0 {
                            x
                        } else {
                            get(1)
                        }
                    }
                    (44, _) => return get(1),
                    _ => panic!("unexpected record {code} {args:?}"),
                };
                values.push(v);
            }
            panic!("missing store")
        }
    }

    #[test]
    fn saturating_conversions_cover_both_sides_of_each_exponent_boundary() {
        let mut signed = evaluator(|b, x, _| b.unary(U::ConvertF32ToI32, x).unwrap());
        let mut unsigned = evaluator(|b, x, _| b.unary(U::ConvertF32ToU32, x).unwrap());
        for exponent in 0..512 {
            for fraction in [0, 1, 0x400000, 0x7fffff] {
                let x = exponent << 23 | fraction;
                assert_eq!(signed(x, 0), f32::from_bits(x) as i32 as u32);
                assert_eq!(unsigned(x, 0), f32::from_bits(x) as u32);
            }
        }
    }

    #[test]
    fn half_order_roundtrip_and_packing_cover_every_low_word() {
        let mut canonical = evaluator(|b, x, _| b.canonical_half(x));
        let mut min = evaluator(|b, x, y| b.binary(B::MinF16, x, y).unwrap());
        let mut max = evaluator(|b, x, y| b.binary(B::MaxF16, x, y).unwrap());
        let mut pack = evaluator(|b, x, y| b.binary(B::PackB32F16, x, y).unwrap());
        let mut sat = evaluator(|b, x, _| b.unary(U::SatPackU8I16, x).unwrap());
        for x in 0..=65535u32 {
            let y = x.reverse_bits() >> 16;
            let word = x | y << 16;
            let byte = |v: u32| (v as i16).clamp(-128, 127) as u8 as u32;
            assert_eq!(sat(word, 0), byte(x) | byte(y) << 8);
            assert_eq!(pack(word, !word), x | !x << 16);
            let float = |v| f32::from_bits(super::super::half::widen(v));
            let a = float(x);
            assert_eq!(canonical(word, 0), if a.is_nan() { 0x7e00 } else { x });
            for other in [y, 0, 0x8000, 0xfc00, 0x7c00, 0x7d00] {
                let b = float(other);
                let (lo, hi) = if a.is_nan() || b.is_nan() {
                    (0x7e00, 0x7e00)
                } else if a.total_cmp(&b).is_lt() {
                    (x, other)
                } else {
                    (other, x)
                };
                assert_eq!(min(word, other), lo);
                assert_eq!(max(word, other), hi);
            }
        }
    }
}
