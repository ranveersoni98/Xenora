// SPDX-License-Identifier: GPL-3.0-or-later
//! LLVM bitstream and VERSION=2 records (LLVM BitCodeFormat and
//! llvm/Bitcode/LLVMBitCodes.h). Only STRTAB uses an abbreviation.

use super::{Binary, ENTRY_POINT, Error, Op, words::Body};
use super::{BufferLoadWidth as Load, BufferStoreWidth as Store};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Stream {
    pub(crate) bytes: Vec<u8>,
    pending: u64,
    bits: u32,
}

impl Stream {
    fn put(&mut self, value: u64, width: u32) {
        self.pending |= value << self.bits;
        self.bits += width;
        if self.bits >= 32 {
            self.bytes.extend((self.pending as u32).to_le_bytes());
            self.pending >>= 32;
            self.bits -= 32;
        }
    }

    fn align(&mut self) {
        if self.bits != 0 {
            self.put(0, 32 - self.bits);
        }
    }

    fn vbr(&mut self, mut value: u64, width: u32) {
        let more = 1 << (width - 1);
        while value >= more {
            self.put((value & (more - 1)) | more, width);
            value >>= width - 1;
        }
        self.put(value, width);
    }

    pub(crate) fn block(&mut self, outer_width: u32, id: u64, body: impl FnOnce(&mut Self)) {
        self.put(1, outer_width);
        self.vbr(id, 8);
        self.vbr(3, 4);
        self.align();
        let start = self.bytes.len();
        self.bytes.extend([0; 4]);
        body(self);
        self.put(0, 3);
        self.align();
        let words = (self.bytes.len() - start - 4) / 4;
        self.bytes[start..start + 4].copy_from_slice(&(words as u32).to_le_bytes());
    }

    pub(crate) fn record(&mut self, code: u64, fields: &[u64]) {
        self.put(3, 3);
        self.vbr(code, 6);
        self.vbr(fields.len() as u64, 6);
        for &field in fields {
            self.vbr(field, 6);
        }
    }

    pub(crate) fn text(&mut self, code: u64, text: &str) {
        self.record(code, &text.bytes().map(u64::from).collect::<Vec<_>>());
    }

    pub(crate) fn names(&mut self, entry: &str) {
        self.put(2, 3); // DEFINE_ABBREV [literal STRTAB_BLOB, blob]
        self.vbr(2, 5);
        self.put(1, 1);
        self.vbr(1, 8);
        self.put(0, 1);
        self.put(5, 3);
        self.put(4, 3);
        self.vbr(entry.len() as u64, 6);
        self.align();
        self.bytes.extend(entry.as_bytes());
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
    }
}

// Metadata node operands use one-based IDs; named metadata uses zero-based IDs.
fn metadata(s: &mut Stream, constants: &BTreeMap<u32, u64>) {
    let mut next = 0;
    let mut item = |code, fields: &[u64]| {
        s.record(code, fields);
        next += 1;
        next
    };
    let entry = item(2, &[6, 0]);
    let [zero, one, two, three, seven, limit] =
        [0, 1, 2, 3, 7, 64].map(|n| item(2, &[1, constants[&n]]));
    let mut string = |text: &str| item(1, &text.bytes().map(u64::from).collect::<Vec<_>>());
    let buffer = string("air.buffer");
    let location = string("air.location_index");
    let read = string("air.read");
    let access = string("air.read_write");
    let space = string("air.address_space");
    let ty = string("air.arg_type_name");
    let name = string("air.arg_name");
    let ptr = string("uint*");
    let input = string("input");
    let output = string("output");
    let grid = string("air.thread_position_in_grid");
    let uint3 = string("uint3");
    let gid = string("gid");
    let group = string("air.max_work_group_size");
    let language = string("Metal");
    let strict = string("air.compile.fast_math_disable");
    let [src, dst] = [(zero, input, read), (one, output, access)].map(|(i, label, access)| {
        item(
            3,
            &[
                i, buffer, location, i, one, access, space, one, ty, ptr, name, label,
            ],
        )
    });
    let index = item(3, &[two, grid, ty, uint3, name, gid]);
    let args = item(3, &[src, dst, index]);
    let empty = item(3, &[]);
    let wg = item(3, &[group, limit]);
    let kernel = item(3, &[entry, empty, args, wg]);
    let version = item(3, &[two, seven, zero]);
    let metal = item(3, &[language, three, two, zero]);
    let options = item(3, &[strict]);
    for (key, node) in [
        ("air.version", version),
        ("air.language_version", metal),
        ("air.compile_options", options),
        ("air.kernel", kernel),
    ] {
        s.text(4, key);
        s.record(10, &[node - 1]);
    }
}

/// A widening immediately followed by narrowing preserves every half except
/// NaNs, which the guest canonicalizes. Track the original half through SSA
/// aliases. A forward walk reaches the fixed point because all uses follow
/// their definitions, including in statically unrolled loops.
fn narrow_half(ops: &[(usize, Op)]) -> Vec<Option<usize>> {
    use xenora_decoder::VectorUnary as U;
    let mut widened = vec![None; ops.len()];
    let mut source = vec![None; ops.len()];
    for (i, &(_, op)) in ops.iter().enumerate() {
        match op {
            // Repeated round trips canonicalize the same low half. Forward
            // the earliest source so even long unrolled chains need only
            // one canonicalization at their last live narrowing.
            Op::Unary(U::ConvertF16ToF32, v) => widened[i] = source[v.0].or(Some(v.0)),
            Op::Unary(U::ConvertF32ToF16, v) => source[i] = widened[v.0],
            Op::Reuse(v) => widened[i] = widened[v.0],
            Op::MergeLanes {
                active, inactive, ..
            } if widened[active.0] == widened[inactive.0] => {
                widened[i] = widened[active.0];
            }
            _ => {}
        }
    }
    source
}

#[test]
fn narrowing_bypasses_only_exact_widenings_and_keeps_shared_uses() {
    use crate::Value;
    use xenora_decoder::VectorUnary as U;
    let mut ops = [
        (0, Op::Load(Load::Dword)),
        (4, Op::Unary(U::ConvertF16ToF32, Value(0))),
        (8, Op::Reuse(Value(1))),
        (12, Op::Unary(U::ConvertF32ToF16, Value(2))),
        (
            16,
            Op::Store {
                value: Value(3),
                width: Store::Dword,
            },
        ),
    ];
    assert_eq!(narrow_half(&ops)[3], Some(0));
    let direct = write(&ops).unwrap();
    let mut chain = ops[..4].to_vec();
    for _ in 0..4 {
        let n = chain.len();
        chain.push((4 * n, Op::Unary(U::ConvertF16ToF32, Value(n - 1))));
        chain.push((4 * n + 4, Op::Unary(U::ConvertF32ToF16, Value(n))));
    }
    let last = chain.len() - 1;
    assert_eq!(narrow_half(&chain)[last], Some(0));
    chain.push((
        4 * (last + 1),
        Op::Store {
            value: Value(last),
            width: Store::Dword,
        },
    ));
    assert_eq!(write(&chain).unwrap(), direct);
    ops[2].1 = Op::Reuse(Value(0));
    assert_eq!(narrow_half(&ops)[3], None);
    assert_ne!(write(&ops).unwrap(), direct);
    ops[2].1 = Op::Reuse(Value(1));
    ops[4].1 = Op::Binary(
        Binary::Vector(xenora_decoder::VectorBinary::Xor),
        Value(1),
        Value(3),
    );
    let mut shared = ops.to_vec();
    shared.push((
        20,
        Op::Store {
            value: Value(4),
            width: Store::Dword,
        },
    ));
    assert!(write(&shared).unwrap().len() > direct.len());
}

pub(super) fn write(ops: &[(usize, Op)]) -> Result<Vec<u8>, Error> {
    if ops
        .iter()
        .filter(|(_, op)| matches!(op, Op::Store { .. }))
        .count()
        != 1
    {
        return Err(Error::Unsupported {
            offset: ops.last().map_or(0, |op| op.0),
        });
    }
    let narrowed = narrow_half(ops);
    let mut live = vec![false; ops.len()];
    let mut operands = Vec::new();
    let mut constants = BTreeMap::new();
    for n in [0, 1, 2, 3, 7, 8, 31, 32, 64, 0xffffff, u32::MAX] {
        constants.insert(n, 0);
    }
    for (i, &(_, op)) in ops.iter().enumerate().rev() {
        live[i] |= matches!(op, Op::Store { .. });
        if live[i] {
            if matches!(op, Op::Unary(kind, _) if super::half::conversion(kind))
                || matches!(
                    op,
                    Op::Binary(
                        Binary::Vector(
                            xenora_decoder::VectorBinary::MinF16
                                | xenora_decoder::VectorBinary::MaxF16
                                | xenora_decoder::VectorBinary::PackB32F16
                        ),
                        ..
                    )
                )
            {
                for n in [
                    13, 16, 0x7c00, 0x7e00, 0x7fff, 0x8000, 0xffff, 0x7fffffff, 0x7f800000,
                    0xffff8000,
                ] {
                    constants.insert(n, 0);
                }
            }
            if let Some(original) = narrowed[i] {
                live[original] = true;
                continue;
            }
            if matches!(
                op,
                Op::Unary(
                    xenora_decoder::VectorUnary::ConvertF32ToI32
                        | xenora_decoder::VectorUnary::ConvertF32ToU32
                        | xenora_decoder::VectorUnary::SatPackU8I16,
                    _
                )
            ) {
                for n in [
                    127, 0xffffff80, 0x7fffffff, 0x80000000, 0x4f000000, 0x4f800000, 0x7f800000,
                ] {
                    constants.insert(n, 0);
                }
            }
            if matches!(op, Op::Unary(kind, _) if super::words::supports_unary(kind)) {
                for n in [
                    4, 16, 24, 255, 0x55555555, 0x33333333, 0x0f0f0f0f, 0x00ff00ff, 0xffff,
                ] {
                    constants.insert(n, 0);
                }
            }
            if let Op::Constant(n) | Op::MergeLanes { mask: n, .. } = op {
                constants.insert(n, 0);
            }
            if let Op::Store { width, .. } = op {
                let mask = match width {
                    Store::Byte => 0xffu32,
                    Store::Short => 0xffff,
                    _ => u32::MAX,
                };
                if mask != u32::MAX {
                    constants.insert(mask, 0);
                    constants.insert(!mask, 0);
                }
            }
            operands.clear();
            op.operands_into(&mut operands);
            for arg in &operands {
                live[arg.0] = true;
            }
        }
    }
    for (i, id) in constants.values_mut().enumerate() {
        *id = i as u64 + 1; // function is value zero
    }
    let input = constants.len() as u64 + 1;
    let output = input + 1;
    let grid = input + 2;
    let mut body = Body::new(grid + 1, &constants);
    // Function instructions reference earlier values by backwards distance.
    let index = body.emit(6, vec![grid, constants[&0]], &[0, 1]);
    let wide = body.emit(3, vec![index, 2, 1], &[0]); // zext to i64 before pointer arithmetic
    let mut values = vec![0; ops.len()];
    let mut loaded = None;
    for (i, &(offset, op)) in ops.iter().enumerate() {
        if !live[i] {
            continue;
        }
        if let Some(original) = narrowed[i] {
            values[i] = body.canonical_half(values[original]);
            continue;
        }
        values[i] = match op {
            Op::Constant(n) => constants[&n],
            Op::Reuse(v) => values[v.0],
            Op::LaneIndex => index,
            Op::Load(width) => {
                let word = *loaded.get_or_insert_with(|| {
                    let ptr = body.emit(43, vec![0, 1, input, wide], &[2, 3]);
                    body.emit(20, vec![ptr, 1, 3, 0], &[0])
                });
                match width {
                    Load::Dword => word,
                    Load::U8 | Load::S8 | Load::U16 | Load::S16 => {
                        let narrow = if matches!(width, Load::U8 | Load::S8) {
                            7
                        } else {
                            8
                        };
                        let extend = if matches!(width, Load::S8 | Load::S16) {
                            2
                        } else {
                            1
                        };
                        let low = body.emit(3, vec![word, narrow, 0], &[0]);
                        body.emit(3, vec![low, 1, extend], &[0])
                    }
                    _ => return Err(Error::Unsupported { offset }),
                }
            }
            Op::MergeLanes {
                mask,
                active,
                inactive,
            } => body.merge(index, mask, values[active.0], values[inactive.0]),
            Op::Unary(kind, v) if super::words::supports_unary(kind) => body
                .unary(kind, values[v.0])
                .ok_or(Error::Unsupported { offset })?,
            Op::Unary(kind, v) => body
                .half(kind, values[v.0])
                .ok_or(Error::Unsupported { offset })?,
            Op::Binary(Binary::Vector(kind), a, b) => body
                .binary(kind, values[a.0], values[b.0])
                .ok_or(Error::Unsupported { offset })?,
            Op::Ternary(kind, a, b, c) => body
                .ternary(kind, values[a.0], values[b.0], values[c.0])
                .ok_or(Error::Unsupported { offset })?,
            Op::Store { value, width } => {
                let ptr = body.emit(43, vec![0, 1, output, wide], &[2, 3]);
                let mut word = values[value.0];
                if width != Store::Dword {
                    let mask = match width {
                        Store::Byte => 0xffu32,
                        Store::Short => 0xffff,
                        _ => return Err(Error::Unsupported { offset }),
                    };
                    let old = body.emit(20, vec![ptr, 1, 3, 0], &[0]);
                    let high = body.emit(2, vec![old, constants[&!mask], 10], &[0, 1]);
                    let low = body.emit(2, vec![word, constants[&mask], 10], &[0, 1]);
                    word = body.emit(2, vec![high, low, 11], &[0, 1]);
                }
                body.emit(44, vec![ptr, word, 3, 0], &[0, 1])
            }
            _ => return Err(Error::Unsupported { offset }),
        };
    }
    let mut s = Stream::default();
    s.bytes.extend(b"BC\xc0\xde");
    s.block(2, 8, |s| {
        s.record(1, &[2]);
        s.block(3, 17, |s| {
            s.record(1, &[11]);
            s.record(2, &[]); // void
            s.record(7, &[32]);
            s.record(7, &[64]);
            s.record(8, &[1,1]); // device uint*
            s.record(12, &[3,1]); // uint3
            s.record(21, &[0,0,3,3,4]);
            s.record(8, &[5,0]);
            s.record(7, &[8]);
            s.record(7, &[16]);
            s.record(3, &[]); // float
            s.record(10, &[]); // half
        });
        s.text(2, "air64_v27-apple-macosx15.0.0");
        s.text(3, "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32");
        let mut function = [0;21];
        function[1] = ENTRY_POINT.len() as u64;
        function[2] = 5;
        s.record(8, &function);
        s.block(3, 11, |s| {
            s.record(1, &[1]);
            for &word in constants.keys() {
                let signed = word as i32;
                s.record(4, &[u64::from(signed.unsigned_abs()) * 2 + u64::from(signed < 0)]);
            }
        });
        s.block(3, 15, |s| metadata(s, &constants));
        s.block(3, 12, |s| {
            s.record(1, &[1]);
            for (code, args) in body.schedule() {
                s.record(code, &args);
            }
            s.record(10, &[]);
        });
    });
    s.block(2, 23, |s| s.names(ENTRY_POINT));
    Ok(s.bytes)
}
