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

pub(super) struct Body<'a> {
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
        self.next += u64::from(code != 44);
        id
    }

    /// Iterative postorder schedules each definition immediately before its
    /// first consumer's subtree closes. Start at the single output store so
    /// identities exposed during lowering cannot leave unused reads behind.
    /// The two buffers are disjoint and all preceding instructions are pure
    /// or nonvolatile loads. No scheduling across control or memory effects.
    pub fn schedule(mut self) -> Vec<(u64, Vec<u64>)> {
        let count = self.records.len();
        debug_assert_eq!(self.records.last().map(|r| r.code), Some(44));
        let base = self.next + 1 - count as u64;
        let mut ids = vec![0; count];
        let mut result = Vec::with_capacity(count);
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
            let id = base + result.len() as u64;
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
