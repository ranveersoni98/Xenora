// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive, opt-in readback contract for native half conversions. The caller
//! owns the real Metal dispatch and must invalidate results on driver changes.
use super::{BufferLoadWidth, BufferStoreWidth, Error, Op, bitcode, wrap};
use crate::Value;
use xenora_decoder::VectorUnary as U;

pub(super) fn conversion(op: U) -> bool {
    matches!(
        op,
        U::ConvertF32ToF16
            | U::ConvertF16ToF32
            | U::ConvertI16ToF16
            | U::ConvertU16ToF16
            | U::ConvertF16ToI16
            | U::ConvertF16ToU16
    )
}

#[derive(Debug)]
pub enum ProbeError<E> {
    Compile(Error),
    Dispatch(E),
    Count {
        actual: usize,
    },
    Mismatch {
        op: U,
        input: u32,
        expected: u32,
        actual: u32,
    },
}

fn library(op: U) -> Result<Vec<u8>, Error> {
    let ops = [
        (0, Op::Load(BufferLoadWidth::Dword)),
        (0, Op::Unary(op, Value(0))),
        (
            0,
            Op::Store {
                value: Value(1),
                width: BufferStoreWidth::Dword,
            },
        ),
    ];
    Ok(wrap(&bitcode::write(&ops)?))
}

/// Dispatch each library on 65,536 words at a time. `readback` must return
/// exactly one word per input in order. All binary32 patterns are checked for
/// narrowing, and every low half for widening and integer conversions.
pub fn verify<E>(
    mut readback: impl FnMut(&[u8], &[u32]) -> Result<Vec<u32>, E>,
) -> Result<(), ProbeError<E>> {
    for op in [
        U::ConvertF16ToF32,
        U::ConvertI16ToF16,
        U::ConvertU16ToF16,
        U::ConvertF16ToI16,
        U::ConvertF16ToU16,
        U::ConvertF32ToF16,
    ] {
        let lib = library(op).map_err(ProbeError::Compile)?;
        let last = if op == U::ConvertF32ToF16 { 65535 } else { 0 };
        let mut inputs = vec![0u32; 65536];
        for page in 0..=last {
            for (low, x) in inputs.iter_mut().enumerate() {
                *x = (page << 16) | low as u32;
            }
            let result = readback(&lib, &inputs).map_err(ProbeError::Dispatch)?;
            if result.len() != inputs.len() {
                return Err(ProbeError::Count {
                    actual: result.len(),
                });
            }
            for (&input, actual) in inputs.iter().zip(result) {
                let expected = match op {
                    U::ConvertF32ToF16 => narrow(input),
                    U::ConvertF16ToF32 => widen(input),
                    U::ConvertI16ToF16 => narrow((input as i16 as f32).to_bits()),
                    U::ConvertU16ToF16 => narrow((input as f32).to_bits()),
                    U::ConvertF16ToI16 => u32::from(f32::from_bits(widen(input)) as i16 as u16),
                    U::ConvertF16ToU16 => u32::from(f32::from_bits(widen(input)) as u16),
                    _ => unreachable!(),
                };
                if actual != expected {
                    return Err(ProbeError::Mismatch {
                        op,
                        input,
                        expected,
                        actual,
                    });
                }
            }
        }
    }
    Ok(())
}

// Independent integer reference: round the retained significand up at a
// midpoint iff the retained low bit is odd. NaNs narrow to positive qNaN.
fn narrow(bits: u32) -> u32 {
    let sign = (bits >> 16) & 0x8000;
    let mag = bits & 0x7fffffff;
    if mag > 0x7f800000 {
        return 0x7e00;
    }
    if mag >= 0x477ff000 {
        return sign | 0x7c00;
    }
    if mag <= 0x33000000 {
        return sign;
    }
    let exponent = mag >> 23;
    let (sig, shift) = if exponent < 113 {
        ((mag & 0x7fffff) | 0x800000, 126 - exponent)
    } else {
        (mag - (112 << 23), 13)
    };
    let retained = sig >> shift;
    let remainder = sig - (retained << shift);
    let half = 1 << (shift - 1);
    sign | (retained + u32::from(remainder > half || (remainder == half && retained & 1 == 1)))
}

pub(super) fn widen(bits: u32) -> u32 {
    let sign = (bits & 0x8000) << 16;
    let fraction = bits & 1023;
    sign | match (bits >> 10) & 31 {
        0 => (fraction as f32 * (1.0 / 16_777_216.0)).to_bits(),
        31 => 0x7f800000 | (fraction << 13),
        e => ((e + 112) << 23) | (fraction << 13),
    }
}

#[test]
fn roundtrip_every_half_and_binary32_ties() {
    for h in 0..=65535 {
        assert_eq!(
            narrow(widen(h)),
            if h & 0x7fff > 0x7c00 { 0x7e00 } else { h }
        );
    }
    for (x, y) in [
        (0x33000000, 0),
        (0x33000001, 1),
        (0x3f801000, 0x3c00),
        (0x3f803000, 0x3c02),
        (0x477fefff, 0x7bff),
        (0xc77ff000, 0xfc00),
    ] {
        assert_eq!(narrow(x), y);
    }
}
