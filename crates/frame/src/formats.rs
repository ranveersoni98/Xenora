// SPDX-License-Identifier: GPL-3.0-or-later

//! Texel layouts of the software reference.

use crate::Format;

/// Encode a linear colour into a colour format; the first
/// [`Format::bytes_per_texel`] bytes are the texel.
pub(crate) fn encode(format: Format, color: [f32; 4]) -> [u8; 8] {
    let mut out = [0; 8];
    match format {
        Format::Rgba16Float => {
            for (bytes, channel) in out.as_chunks_mut::<2>().0.iter_mut().zip(color) {
                *bytes = half(channel).to_le_bytes();
            }
        }
        Format::Bgra8Unorm => {
            out[..4].copy_from_slice(&[color[2], color[1], color[0], color[3]].map(unorm8));
        }
        // A8 has one channel and it is alpha; writing RGB would store red
        // in a surface every consumer reads as alpha.
        Format::A8Unorm => out[0] = unorm8(color[3]),
        _ => out[..4].copy_from_slice(&color.map(unorm8)),
    }
    out
}

fn unorm8(value: f32) -> u8 {
    if value.is_nan() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// A `D24_UNORM_S8_UINT` texel: depth in the low 24 bits, stencil above.
pub(crate) fn d24s8(depth: f32, stencil: u8) -> u32 {
    let depth = (f64::from(depth.clamp(0.0, 1.0)) * 16_777_215.0 + 0.5) as u32;
    depth | u32::from(stencil) << 24
}

/// The nearest binary16 value, ties to even.
pub(crate) fn half(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32;
    let mantissa = bits & 0x7f_ffff;
    if exponent == 0xff {
        return sign | 0x7c00 | if mantissa == 0 { 0 } else { 0x200 };
    }
    let rebased = exponent - 127 + 15;
    if rebased >= 0x1f {
        return sign | 0x7c00;
    }
    // A subnormal result shifts the whole significand into the fraction.
    let (significand, shift) = if rebased <= 0 {
        if rebased < -10 {
            return sign;
        }
        (mantissa | 0x80_0000, (14 - rebased) as u32)
    } else {
        (mantissa | (rebased as u32) << 23, 13)
    };
    let mut result = significand >> shift;
    let rest = significand & ((1 << shift) - 1);
    let midpoint = 1 << (shift - 1);
    if rest > midpoint || (rest == midpoint && result & 1 == 1) {
        result += 1;
    }
    sign | result as u16
}

/// The value of a binary16 pattern.
pub(crate) fn from_half(pattern: u16) -> f32 {
    let sign = if pattern & 0x8000 == 0 { 1.0 } else { -1.0 };
    let exponent = i32::from((pattern >> 10) & 0x1f);
    let fraction = f32::from(pattern & 0x3ff);
    match exponent {
        0 => sign * fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => sign * f32::INFINITY,
        31 => f32::NAN,
        _ => sign * (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary16_rounds_to_even_and_keeps_special_values() {
        for (value, pattern) in [
            (0.0, 0x0000),
            (-0.0, 0x8000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (0.5, 0x3800),
            (65504.0, 0x7bff),
            (65520.0, 0x7c00),
            (f32::INFINITY, 0x7c00),
            // Halfway between 1.0 and the next value rounds to even.
            (1.0 + 1.0 / 2048.0, 0x3c00),
            (1.0 + 3.0 / 2048.0, 0x3c02),
            // The smallest subnormal and half of it.
            (2f32.powi(-24), 0x0001),
            (2f32.powi(-25), 0x0000),
            (3.0 * 2f32.powi(-25), 0x0002),
            (2f32.powi(-14), 0x0400),
        ] {
            assert_eq!(half(value), pattern, "{value}");
        }
        assert!(from_half(half(f32::NAN)).is_nan());
        for pattern in [0x0001, 0x03ff, 0x0400, 0x3555, 0x7bff, 0xc000] {
            assert_eq!(half(from_half(pattern)), pattern);
        }
    }

    #[test]
    fn depth_stencil_and_colour_layouts() {
        assert_eq!(d24s8(1.0, 0xab), 0xabff_ffff);
        assert_eq!(d24s8(0.5, 0), 0x0080_0000);
        assert_eq!(
            encode(Format::Bgra8Unorm, [1.0, 0.5, 0.0, 1.0])[..4],
            [0, 128, 255, 255]
        );
        assert_eq!(
            encode(Format::Rgba16Float, [1.0, 0.5, -2.0, 0.0]),
            [0x00, 0x3c, 0x00, 0x38, 0x00, 0xc0, 0x00, 0x00]
        );
        // A8 writes the alpha channel alone into its one byte.
        assert_eq!(
            encode(Format::A8Unorm, [1.0, 0.5, 0.0, 0.25]),
            [64, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
