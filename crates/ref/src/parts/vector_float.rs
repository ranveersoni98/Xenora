fn f32_nan(bits: u32) -> bool {
    bits & 0x7fff_ffff > 0x7f80_0000
}

fn f32_subnormal(bits: u32) -> bool {
    bits & 0x7f80_0000 == 0 && bits & 0x007f_ffff != 0
}

/// Sign, integer significand and power of two of a finite binary32 value
/// that is zero or normal: |x| = significand * 2^power.
fn f32_split(bits: u32) -> (bool, u128, i32) {
    let biased = ((bits >> 23) & 0xff) as i32;
    let significand = if biased == 0 {
        0
    } else {
        u128::from(bits & 0x007f_ffff | 0x0080_0000)
    };
    (bits >> 31 == 1, significand, biased - 150)
}

/// Guide pages 132 and 133, IEEE_MODE read as irrelevant once signalling NaNs
/// are refused: a quiet NaN gives the other operand (S1 when both are NaN), a
/// +0/-0 pair gives -0 for MIN and +0 for MAX, otherwise S0 < S1 ? S0 : S1
/// (MIN) or S0 >= S1 ? S0 : S1 (MAX; S0 > S1 outside IEEE mode selects the
/// same bits). The order is the integer order of the sign-magnitude words.
fn f32_select(minimum: bool, a: u32, b: u32) -> Option<u32> {
    let signalling = |x: u32| f32_nan(x) && x & 0x0040_0000 == 0;
    if signalling(a) || signalling(b) {
        return None;
    }
    if f32_nan(a) {
        return Some(b);
    }
    if f32_nan(b) {
        return Some(a);
    }
    if (a | b) & 0x7fff_ffff == 0 {
        return Some(if minimum { a | b } else { a & b });
    }
    // Negative values order by decreasing magnitude, positive by increasing.
    let key = |x: u32| -> i64 {
        let magnitude = i64::from(x & 0x7fff_ffff);
        if x >> 31 == 1 { -magnitude } else { magnitude }
    };
    let take_a = if minimum {
        key(a) < key(b)
    } else {
        key(a) >= key(b)
    };
    Some(if take_a { a } else { b })
}

/// Correctly rounded (nearest even) binary32 sum of two non-NaN words.
fn f32_add(a: u32, b: u32, preserve_subnormals: bool) -> Option<u32> {
    const INFINITY: u32 = 0x7f80_0000;
    let infinite = |x: u32| x & 0x7fff_ffff == INFINITY;
    match (infinite(a), infinite(b)) {
        // +inf + -inf is NaN.
        (true, true) => return (a == b).then_some(a),
        (true, false) => return Some(a),
        (false, true) => return Some(b),
        (false, false) => {}
    }
    let split = |bits| {
        if preserve_subnormals && f32_subnormal(bits) {
            (
                bits & 0x8000_0000 != 0,
                u128::from(bits & 0x007f_ffff),
                -149,
            )
        } else {
            f32_split(bits)
        }
    };
    let (sign_a, mut significand_a, power_a) = split(a);
    let (sign_b, mut significand_b, power_b) = split(b);
    if significand_a == 0 && significand_b == 0 {
        // Only -0 + -0 is -0 under round to nearest.
        return Some(a & b);
    }
    if significand_a == 0 {
        return Some(b);
    }
    if significand_b == 0 {
        return Some(a);
    }
    // Align on the lower power. A gap above 100 leaves the smaller operand
    // far below a quarter unit of the larger normal one, which is then exact.
    let power = power_a.min(power_b);
    let gap = power_a.abs_diff(power_b);
    if gap > 100 {
        return Some(if power_a > power_b { a } else { b });
    }
    if power_a > power_b {
        significand_a <<= gap;
    } else {
        significand_b <<= gap;
    }
    let signed = |negative: bool, value: u128| {
        let value = value as i128;
        if negative { -value } else { value }
    };
    let sum = signed(sign_a, significand_a) + signed(sign_b, significand_b);
    if sum == 0 {
        // An exact cancellation is +0 under round to nearest.
        return Some(0);
    }
    let magnitude = sum.unsigned_abs();
    f32_round(sum < 0, magnitude, power).or_else(|| {
        // Binary32 addition has an exact subnormal result when the sum is
        // below the smallest normal: both inputs are multiples of 2^-149.
        preserve_subnormals.then(|| {
            let sign = u32::from(sum < 0) << 31;
            sign | (magnitude << (power + 149)) as u32
        })
    })
}

fn lds_f32_add(old: u32, operand: u32) -> u32 {
    if f32_nan(old) {
        return old | 0x0040_0000;
    }
    if f32_nan(operand) {
        return operand | 0x0040_0000;
    }
    f32_add(old, operand, true).unwrap_or(0xffc0_0000)
}

/// Guide 12.12 V_MED3_F32. Quiet NaNs take the MIN3 branch through the
/// guide's V_MIN_F32 selection rule; signalling NaNs stay outside the modeled
/// domain because IEEE_MODE/Quiet() are not pinned.
fn f32_median(a: u32, b: u32, c: u32) -> Option<u32> {
    let signalling = |x: u32| f32_nan(x) && x & 0x0040_0000 == 0;
    if signalling(a) || signalling(b) || signalling(c) {
        return None;
    }
    let min3 = f32_select(true, f32_select(true, a, b)?, c)?;
    if f32_nan(a) || f32_nan(b) || f32_nan(c) {
        return Some(min3);
    }
    let max3 = f32_select(false, f32_select(false, a, b)?, c)?;
    let equal = |x: u32, y: u32| f32::from_bits(x) == f32::from_bits(y);
    if equal(max3, a) {
        f32_select(false, b, c)
    } else if equal(max3, b) {
        f32_select(false, a, c)
    } else {
        f32_select(false, a, b)
    }
}

/// Binary32 product under the DX9 legacy rule: zero times anything is zero.
/// The guide does not pin the sign of that forced zero; this reference keeps
/// the ordinary multiplication sign bit and the verification does not treat
/// the sign as specified.
fn f32_multiply_legacy(a: u32, b: u32) -> Option<u32> {
    let zero = |x: u32| x & 0x7fff_ffff == 0;
    if zero(a) || zero(b) {
        return Some((a ^ b) & 0x8000_0000);
    }
    if f32_subnormal(a) || f32_subnormal(b) || f32_nan(a) || f32_nan(b) {
        return None;
    }
    f32_multiply(a, b)
}

/// Correctly rounded (nearest even) binary32 product of two non-NaN words.
fn f32_multiply(a: u32, b: u32) -> Option<u32> {
    let sign = (a ^ b) & 0x8000_0000;
    let infinite = |x: u32| x & 0x7fff_ffff == 0x7f80_0000;
    let zero = |x: u32| x & 0x7fff_ffff == 0;
    if infinite(a) || infinite(b) {
        // 0 * inf is NaN.
        return (!zero(a) && !zero(b)).then_some(sign | 0x7f80_0000);
    }
    let (_, significand_a, power_a) = f32_split(a);
    let (_, significand_b, power_b) = f32_split(b);
    if significand_a == 0 || significand_b == 0 {
        return Some(sign);
    }
    f32_round(sign != 0, significand_a * significand_b, power_a + power_b)
}

/// Encode `magnitude * 2^power` (nonzero) rounded to nearest even, or `None`
/// when the exact value is below 2^-126 (MODE.FP_DENORM output flushing is
/// not pinned). Overflow gives infinity.
fn f32_round(negative: bool, magnitude: u128, power: i32) -> Option<u32> {
    let width = 128 - magnitude.leading_zeros() as i32;
    // magnitude * 2^power lies in [2^(width - 1 + power), 2^(width + power)).
    if width - 1 + power < -126 {
        return None;
    }
    let shift = width - 24;
    let (mut significand, mut shift) = if shift > 0 {
        let kept = magnitude >> shift;
        let remainder = magnitude - (kept << shift);
        let half = 1_u128 << (shift - 1);
        let up = remainder > half || (remainder == half && kept % 2 == 1);
        (kept + u128::from(up), shift)
    } else {
        (magnitude << -shift, shift)
    };
    if significand == 1 << 24 {
        significand >>= 1;
        shift += 1;
    }
    let biased = shift + power + 23 + 127;
    let sign = u32::from(negative) << 31;
    if biased >= 255 {
        return Some(sign | 0x7f80_0000);
    }
    Some(sign | (biased as u32) << 23 | (significand as u32 & 0x007f_ffff))
}

/// VOP1 32-bit integer and bit forms with a general SRC0, the binary32
/// rounding forms and the integer to binary32 conversions (AMD RDNA 2 ISA
/// guide section 12.8). None writes VCC or SCC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorUnary {
    /// 55: D = ~S0.
    Not,
    /// 56: D[31:0] = S0[0:31].
    ReverseBits,
    /// 57: zeros before the first one from the MSB, -1 if none.
    FindFirstOneFromMsb,
    /// 58: position of the first one from the LSB, -1 if none.
    FindFirstOneFromLsb,
    /// 59: bits after the sign bit that equal it, from the MSB; -1 if all
    /// 32 bits are equal.
    FindSignChange,
    /// 33: binary32 integral part, toward zero.
    Truncate,
    /// 34: binary32 rounded toward +infinity.
    Ceiling,
    /// 35: binary32 rounded to nearest, ties to even.
    RoundNearestEven,
    /// 36: binary32 rounded toward -infinity.
    Floor,
    /// 5: D.f = (float)S0.i.
    ConvertI32ToF32,
    /// 6: D.f = (float)S0.u.
    ConvertU32ToF32,
    /// 17-20: D.f = (float)S0.u[8n+7:8n] for byte n.
    ConvertUbyteToF32(u8),
    /// 11: D.f = (float)S0.f16 (exact, denormal inputs accepted).
    ConvertF16ToF32,
    /// 10: D.f16 = flt32_to_flt16(S0.f) with round-to-nearest-even and
    /// denormals created when appropriate.
    ConvertF32ToF16,
    /// 80: D.f16 = (half)S0.u16 with round-to-nearest-even.
    ConvertU16ToF16,
    /// 81: D.f16 = (half)S0.i16 with round-to-nearest-even.
    ConvertI16ToF16,
    /// 82: D.u16 = (unsigned short)S0.f16, truncation and saturation.
    ConvertF16ToU16,
    /// 83: D.i16 = (short)S0.f16, truncation and saturation.
    ConvertF16ToI16,
    /// 7: D.u = (unsigned)S0.f, truncation with saturation, NaN to zero.
    ConvertF32ToU32,
    /// 8: D.i = (int)S0.f, truncation with saturation, NaN to zero.
    ConvertF32ToI32,
    /// 12: D.i = floor(S0.f + 0.5), ties toward positive infinity.
    ConvertRpiF32ToI32,
    /// 13: D.i = (int)floor(S0.f), saturation, NaN to zero.
    ConvertFlrF32ToI32,
    /// 14: D.f = the exact 4-bit signed offset of S0[3:0].
    ConvertI4ToF32,
    /// 93: D.f16 = trunc(S0.f16), toward zero.
    TruncateF16,
    /// 91: D.f16 = floor(S0.f16), toward -infinity.
    FloorF16,
    /// 92: D.f16 = ceil(S0.f16), toward +infinity.
    CeilingF16,
    /// 94: D.f16 = round-to-nearest-even integral value.
    RoundNearestEvenF16,
    /// 98: D.u32 = {16'b0, sat8(S0[31:16]), sat8(S0[15:0])}.
    SatPackU8I16,
    /// 95: D.f16 = S0.f16 + -floor(S0.f16), the DX fractional part.
    FractF16,
    /// 89: D.f16 = Mantissa(S0.f16), the binary significant.
    FrexpMantF16,
    /// 90: D.i16 = free exponent of S0.f16, zero for infinity and NaN.
    FrexpExpI16F16,
    /// 32: D.f = S0.f + -floor(S0.f), the DX fractional part.
    FractF32,
    /// 64: D.f = Mantissa(S0.f), the binary significant.
    FrexpMantF32,
    /// 63: D.i = free exponent of S0.f, zero for infinity and NaN.
    FrexpExpI32F32,
}

impl VectorUnary {
    /// Opcode bits 16-9 of the VOP1 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            55 => Self::Not,
            56 => Self::ReverseBits,
            57 => Self::FindFirstOneFromMsb,
            58 => Self::FindFirstOneFromLsb,
            59 => Self::FindSignChange,
            33 => Self::Truncate,
            34 => Self::Ceiling,
            35 => Self::RoundNearestEven,
            36 => Self::Floor,
            5 => Self::ConvertI32ToF32,
            6 => Self::ConvertU32ToF32,
            17..=20 => Self::ConvertUbyteToF32(opcode - 17),
            10 => Self::ConvertF32ToF16,
            11 => Self::ConvertF16ToF32,
            80 => Self::ConvertU16ToF16,
            81 => Self::ConvertI16ToF16,
            82 => Self::ConvertF16ToU16,
            83 => Self::ConvertF16ToI16,
            7 => Self::ConvertF32ToU32,
            8 => Self::ConvertF32ToI32,
            12 => Self::ConvertRpiF32ToI32,
            13 => Self::ConvertFlrF32ToI32,
            14 => Self::ConvertI4ToF32,
            93 => Self::TruncateF16,
            91 => Self::FloorF16,
            92 => Self::CeilingF16,
            94 => Self::RoundNearestEvenF16,
            98 => Self::SatPackU8I16,
            95 => Self::FractF16,
            89 => Self::FrexpMantF16,
            90 => Self::FrexpExpI16F16,
            32 => Self::FractF32,
            64 => Self::FrexpMantF32,
            63 => Self::FrexpExpI32F32,
            _ => return None,
        })
    }

    /// The forms with a narrowed float or half source domain, which refuse
    /// integer inline constants.
    fn is_float(self) -> bool {
        matches!(
            self,
            Self::Truncate
                | Self::Ceiling
                | Self::RoundNearestEven
                | Self::Floor
                | Self::ConvertF16ToF32
                | Self::ConvertF32ToF16
                | Self::ConvertF16ToU16
                | Self::ConvertF16ToI16
                | Self::ConvertF32ToU32
                | Self::ConvertF32ToI32
                | Self::ConvertRpiF32ToI32
                | Self::ConvertFlrF32ToI32
                | Self::TruncateF16
                | Self::FloorF16
                | Self::CeilingF16
                | Self::RoundNearestEvenF16
                | Self::FractF16
                | Self::FrexpMantF16
                | Self::FrexpExpI16F16
                | Self::FractF32
                | Self::FrexpMantF32
                | Self::FrexpExpI32F32
        )
    }

    /// D for S0, or `None` for an input outside the modeled domain.
    fn apply(self, s0: u32) -> Option<u32> {
        match self {
            Self::ConvertF16ToF32 => {
                let half = (s0 & 0xffff) as u16;
                if half & 0x7c00 == 0x7c00 && half & 0x03ff != 0 {
                    return None;
                }
                Some(f16_to_f32_bits(half))
            }
            Self::ConvertF32ToF16 => f32_to_f16_bits(s0).map(u32::from),
            Self::ConvertU16ToF16 => Some(u32::from(u16_to_f16_bits((s0 & 0xffff) as u16))),
            Self::ConvertI16ToF16 => Some(u32::from(i16_to_f16_bits((s0 & 0xffff) as i16))),
            Self::ConvertF16ToU16 => f16_to_u16_bits((s0 & 0xffff) as u16).map(u32::from),
            Self::ConvertF16ToI16 => f16_to_i16_bits((s0 & 0xffff) as u16).map(u32::from),
            // Guide 12.8 (page 138): truncate toward zero, saturate out-of-range
            // values and infinity, convert NaN to zero. Host casts implement
            // exactly that contract on IEEE hardware.
            Self::ConvertF32ToU32 => Some(f32::from_bits(s0) as u32),
            Self::ConvertF32ToI32 => Some(f32::from_bits(s0) as i32 as u32),
            Self::ConvertRpiF32ToI32 => {
                // Guide 12.8: nearest integer, with ties toward +infinity.
                // Compare the exact fractional part instead of adding 0.5
                // in binary32, which could round at large integral inputs.
                let value = f32::from_bits(s0);
                let integral = value.trunc() as i32;
                let fraction = value.fract();
                let rounded = if fraction >= 0.5 {
                    integral.saturating_add(1)
                } else if fraction < -0.5 {
                    integral.saturating_sub(1)
                } else {
                    integral
                };
                Some(rounded as u32)
            }
            Self::ConvertFlrF32ToI32 => Some(f32::from_bits(s0).floor() as i32 as u32),
            Self::ConvertI4ToF32 => Some(i4_to_f32_bits(s0)),
            Self::TruncateF16 => f16_integral((s0 & 0xffff) as u16, 0).map(u32::from),
            Self::FloorF16 => f16_integral((s0 & 0xffff) as u16, 1).map(u32::from),
            Self::CeilingF16 => f16_integral((s0 & 0xffff) as u16, 2).map(u32::from),
            Self::RoundNearestEvenF16 => f16_integral((s0 & 0xffff) as u16, 3).map(u32::from),
            Self::SatPackU8I16 => Some(sat_pack_u8_i16(s0)),
            Self::FractF16 => f16_fract((s0 & 0xffff) as u16).map(u32::from),
            Self::FrexpMantF16 => f16_frexp_mant((s0 & 0xffff) as u16).map(u32::from),
            Self::FrexpExpI16F16 => Some(f16_frexp_exp((s0 & 0xffff) as u16)),
            Self::FractF32 => f32_fract(s0),
            Self::FrexpMantF32 => f32_frexp_mant(s0),
            Self::FrexpExpI32F32 => Some(f32_frexp_exp(s0)),
            _ if self.is_float() => round_f32(self, s0),
            _ => Some(self.apply_integer(s0)),
        }
    }

    fn apply_integer(self, s0: u32) -> u32 {
        // -1 (all ones) when the scan finds nothing.
        let found = |index: u32| if index == 32 { u32::MAX } else { index };
        match self {
            Self::Not => !s0,
            Self::ReverseBits => s0.reverse_bits(),
            Self::FindFirstOneFromMsb => found(s0.leading_zeros()),
            Self::FindFirstOneFromLsb => found(s0.trailing_zeros()),
            Self::FindSignChange => {
                // Normalize to a non-negative word: the run after the sign bit
                // is then a run of zeros.
                let positive = if (s0 as i32) < 0 { !s0 } else { s0 };
                found(positive.leading_zeros())
            }
            // Guide 12.8 (pages 138-139). The host conversion rounds to
            // nearest, ties to even: MODE.FP_ROUND[1:0] = 0, the pinned mode.
            // Bytes and values below 2^24 are exact.
            Self::ConvertI32ToF32 => (s0 as i32 as f32).to_bits(),
            Self::ConvertU32ToF32 => (s0 as f32).to_bits(),
            Self::ConvertUbyteToF32(byte) => f32::from((s0 >> (8 * byte)) as u8).to_bits(),
            _ => unreachable!("binary32 rounding is handled by round_f32"),
        }
    }
}

/// Exact binary16 to binary32 conversion of the low 16 bits (guide 12.8).
/// Exact binary32 to binary16 conversion with round-toward-zero (guide 12.7,
/// printed page 135). NaN is outside the verified domain.
fn f32_to_f16_rtz_bits(bits: u32) -> Option<u16> {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some(sign | 0x7c00);
    }
    if raw_exp == 0 {
        return Some(sign);
    }
    let exponent = raw_exp as i32 - 127;
    if exponent > 15 {
        return Some(sign | 0x7c00);
    }
    let significand = fraction | 0x80_0000;
    if exponent >= -14 {
        let e16 = (exponent + 15) as u16;
        let mantissa = ((significand >> 13) & 0x3ff) as u16;
        return Some(sign | (e16 << 10) | mantissa);
    }
    let shift = (-exponent - 1) as u32;
    let value = if shift >= 32 { 0 } else { significand >> shift };
    Some(sign | (value & 0xffff) as u16)
}

/// Exact binary16 scaling by `2^exponent` (guide 12.7), with round-to-nearest-
/// even only when a subnormal result loses bits. `None` for a NaN input.
fn f16_ldexp(bits: u16, exponent_bits: u16) -> Option<u16> {
    let sign = bits & 0x8000;
    let raw = (bits >> 10) & 0x1f;
    let fraction = bits & 0x3ff;
    if raw == 31 {
        return ((bits & 0x3ff) == 0).then_some(bits);
    }
    if raw == 0 && fraction == 0 {
        return Some(sign);
    }
    let mut mag = u32::from(if raw == 0 { fraction } else { 1024 + fraction });
    let mut exp =
        if raw == 0 { -24 } else { i32::from(raw) - 25 } + i32::from(exponent_bits as i16);
    if exp > 5 {
        return Some(sign | 0x7c00);
    }
    while mag < 1024 && exp > -24 {
        mag <<= 1;
        exp -= 1;
    }
    if mag >= 1024 && exp >= -24 {
        return Some(sign | (((exp + 25) as u16) << 10) | ((mag - 1024) as u16));
    }
    let shift = -(exp + 24);
    let mut q = 0u32;
    if shift == 0 {
        q = mag;
    } else if shift < 32 {
        q = mag >> shift as u32;
        let mask = (1u32 << shift as u32) - 1;
        let remainder = mag & mask;
        let halfway = 1u32 << (shift - 1) as u32;
        if remainder > halfway || (remainder == halfway && q & 1 != 0) {
            q += 1;
        }
    }
    Some(sign | if q >= 1024 { 0x0400 } else { q as u16 })
}

fn f16_to_f32_bits(half: u16) -> u32 {
    let sign = u32::from(half & 0x8000) << 16;
    let raw_exp = u32::from((half >> 10) & 0x1f);
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0 {
        if fraction == 0 {
            return sign;
        }
        // Normalize the subnormal significand into a binary32 fraction.
        let mut fraction = fraction;
        let mut exponent: i32 = -14;
        while fraction & 0x400 == 0 {
            fraction <<= 1;
            exponent -= 1;
        }
        return sign | (((exponent + 127) as u32) << 23) | ((fraction & 0x3ff) << 13);
    }
    if raw_exp == 31 {
        return sign | 0x7f80_0000 | (fraction << 13);
    }
    sign | ((raw_exp + 127 - 15) << 23) | (fraction << 13)
}

/// Round binary32 bits to binary16 with round-to-nearest-even on the pinned
/// allow-denormals mode, or `None` for a NaN input (outside the domain).
fn f32_to_f16_bits(bits: u32) -> Option<u16> {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return if fraction != 0 {
            None
        } else {
            Some(sign | 0x7c00)
        };
    }
    if raw_exp == 0 {
        return Some(sign);
    }
    let exponent = raw_exp as i32 - 127;
    let significand = fraction | 0x80_0000;
    if exponent > 15 {
        return Some(sign | 0x7c00);
    }
    if exponent >= -14 {
        let mut e16 = (exponent + 15) as u32;
        let mut mant = (significand >> 13) & 0x3ff;
        let round = significand & 0x1fff;
        if round > 0x1000 || (round == 0x1000 && mant & 1 == 1) {
            mant += 1;
        }
        if mant == 0x400 {
            mant = 0;
            e16 += 1;
        }
        if e16 >= 31 {
            return Some(sign | 0x7c00);
        }
        return Some(sign | ((e16 as u16) << 10) | (mant as u16));
    }
    let shift = -exponent - 1;
    let mut value = if shift >= 32 {
        0
    } else {
        significand >> (shift as u32)
    };
    let (guard, sticky) = if shift >= 32 {
        (false, significand != 0)
    } else {
        let sh = shift as u32;
        if sh == 0 {
            (false, false)
        } else {
            (
                (significand >> (sh - 1)) & 1 == 1,
                significand & ((1u32 << (sh - 1)) - 1) != 0,
            )
        }
    };
    if guard && (sticky || value & 1 == 1) {
        value += 1;
    }
    Some(sign | (value & 0xffff) as u16)
}

/// Truncating binary16 to unsigned 16-bit conversion with saturation (guide
/// 12.8, printed page 146). NaN is outside the verified domain.
fn f16_to_u16_bits(half: u16) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 {
            None
        } else if negative {
            Some(0)
        } else {
            Some(u16::MAX)
        };
    }
    if negative || raw_exp == 0 {
        return Some(0);
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = u64::from(fraction | 0x400);
    let shift = 10 - exponent;
    let value = if shift > 0 {
        magnitude >> shift as u32
    } else {
        magnitude << (-shift) as u32
    };
    Some(value.min(u64::from(u16::MAX)) as u16)
}

/// Truncating binary16 to signed 16-bit conversion with saturation (guide
/// 12.8, printed page 146). The result is the low 16 two's-complement bits.
fn f16_to_i16_bits(half: u16) -> Option<u16> {
    let negative = half & 0x8000 != 0;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 {
            None
        } else if negative {
            Some(0x8000)
        } else {
            Some(0x7fff)
        };
    }
    if raw_exp == 0 {
        return Some(0);
    }
    let exponent = i32::from(raw_exp) - 15;
    let magnitude = i64::from(fraction | 0x400);
    let shift = 10 - exponent;
    let value = if shift > 0 {
        magnitude >> shift as u32
    } else {
        magnitude << (-shift) as u32
    };
    let value = if negative { -value } else { value };
    Some(value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16 as u16)
}

/// The guide's exact 4-bit signed offset table (page 139): the signed low
/// nibble scaled by 1/16.
/// Guide 12.8 rounding of a binary16 value to an integral binary16 value
/// (printed page 148). Mode 0 truncates, 1 floors, 2 ceilings and 3 rounds to
/// nearest even on the printed pseudocode. NaN is outside the domain.
fn f16_integral(half: u16, mode: u8) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return if fraction != 0 { None } else { Some(half) };
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(half);
        }
        return Some(match mode {
            0 => sign,
            1 if sign != 0 => 0xbc00,
            1 => 0x0000,
            2 if sign != 0 => 0x8000,
            2 => 0x3c00,
            _ => sign,
        });
    }
    let exponent = i32::from(raw_exp) - 15;
    if exponent >= 11 {
        return Some(half);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = fraction | 0x400;
    let whole = magnitude >> drop;
    let remainder = magnitude & ((1 << drop) - 1);
    if remainder == 0 {
        return Some(half);
    }
    let negative = sign != 0;
    let magnitude = match mode {
        0 => whole,
        1 if negative => whole + 1,
        1 => whole,
        2 if negative => whole,
        2 => whole + 1,
        _ => {
            let half = 1u32 << (drop - 1);
            whole + u32::from(remainder > half || (remainder == half && whole & 1 == 1))
        }
    };
    Some(f16_from_integer(negative, magnitude))
}

/// Encode a sign and an integral magnitude as binary16, preserving a negative
/// zero result. The magnitude is at most 2049.
fn f16_from_integer(negative: bool, magnitude: u32) -> u16 {
    let sign = if negative { 0x8000u16 } else { 0 };
    if magnitude == 0 {
        return sign;
    }
    let top = 31 - magnitude.leading_zeros();
    let fraction = if top <= 10 {
        (magnitude << (10 - top)) & 0x3ff
    } else {
        0
    };
    sign | (((top as u16) + 15) << 10) | fraction as u16
}

/// Guide 12.8 packed saturation: each signed 16-bit lane clamped to
/// [-128, 127] and stored as a byte, with the upper destination half zero.
fn sat_pack_u8_i16(source: u32) -> u32 {
    let saturate = |lane: u32| -> u32 {
        let value = i32::from(lane as u16 as i16).clamp(-128, 127) as i8 as u8;
        u32::from(value)
    };
    saturate(source & 0xffff) | (saturate(source >> 16) << 8)
}

/// Guide 12.8 binary16 fractional part (printed page 149): the exact residual
/// `S0 - floor(S0)` rounded once to binary16, so negative inputs give a positive
/// fraction. NaN and infinity produce a NaN result and are outside the domain.
fn f16_fract(half: u16) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = u32::from(half & 0x3ff);
    if raw_exp == 0x1f {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return if sign == 0 {
            Some(half)
        } else {
            Some(f16_round(false, u64::from((1u32 << 24) - fraction), -24))
        };
    }
    let exponent = i32::from(raw_exp) - 15;
    if exponent >= 11 {
        return Some(0);
    }
    let drop = (10 - exponent) as u32;
    let magnitude = u64::from(fraction | 0x400);
    let remainder = magnitude & ((1u64 << drop) - 1);
    if remainder == 0 {
        return Some(0);
    }
    Some(if sign == 0 {
        f16_round(false, remainder, exponent - 10)
    } else {
        f16_round(false, (1u64 << drop) - remainder, exponent - 10)
    })
}

/// Guide 12.8 binary16 binary significant (printed page 148): the value
/// normalized into [0.5, 1). Infinities pass through and zeros keep their sign.
fn f16_frexp_mant(half: u16) -> Option<u16> {
    let sign = half & 0x8000;
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return (fraction == 0).then_some(half);
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(half);
        }
        let mut significand = fraction;
        while significand & 0x400 == 0 {
            significand <<= 1;
        }
        return Some(sign | (14 << 10) | (significand & 0x3ff));
    }
    Some(sign | (14 << 10) | fraction)
}

/// Guide 12.8 binary16 free exponent (printed page 148): the exponent of the
/// normalized value, zero for zero, infinity and NaN, as the low 16
/// two's-complement bits.
fn f16_frexp_exp(half: u16) -> u32 {
    let raw_exp = (half >> 10) & 0x1f;
    let fraction = half & 0x3ff;
    if raw_exp == 0x1f {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x400 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return u32::from((-13 - shift) as i16 as u16);
    }
    u32::from((i32::from(raw_exp) - 14) as i16 as u16)
}

/// Round `magnitude * 2^exponent` to binary32 with round-to-nearest-even and a
/// positive sign; the caller passes an exact integer-scaled residual.
fn f32_from_parts(magnitude: u64, exponent: i32) -> u32 {
    if magnitude == 0 {
        return 0;
    }
    let top = 63 - magnitude.leading_zeros() as i32;
    let mut value_exp = exponent + top;
    if value_exp > 127 {
        return 0x7f80_0000;
    }
    if value_exp >= -126 {
        let drop = top - 23;
        let mut mantissa = if drop > 0 {
            let divisor = 1u64 << drop as u32;
            let quotient = magnitude / divisor;
            let remainder = magnitude % divisor;
            let twice = remainder * 2;
            quotient + u64::from(twice > divisor || (twice == divisor && quotient % 2 == 1))
        } else {
            magnitude << (-drop) as u32
        };
        if mantissa == 1 << 24 {
            mantissa >>= 1;
            value_exp += 1;
        }
        if value_exp > 127 {
            return 0x7f80_0000;
        }
        return ((value_exp + 127) as u32) << 23 | (mantissa as u32 & 0x7f_ffff);
    }
    let shift = exponent + 149;
    if !(0..64).contains(&shift) {
        return 0;
    }
    let mut value = magnitude >> shift as u32;
    if shift > 0 {
        let divisor = 1u64 << shift as u32;
        let remainder = magnitude % divisor;
        let twice = remainder * 2;
        if twice > divisor || (twice == divisor && value % 2 == 1) {
            value += 1;
        }
    }
    value as u32
}

/// Guide 12.8 binary32 fractional part (printed page 148), the DX rule. NaN and
/// infinity produce a NaN result and are outside the domain.
fn f32_fract(bits: u32) -> Option<u32> {
    let sign = bits >> 31 == 1;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return None;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(0);
        }
        return if sign { Some(0x3f80_0000) } else { Some(bits) };
    }
    let exponent = raw_exp as i32 - 127;
    if exponent >= 23 {
        return Some(0);
    }
    let magnitude = u64::from(fraction | 0x80_0000);
    if !sign {
        if exponent < 0 {
            return Some(bits);
        }
        let drop = (23 - exponent) as u32;
        let remainder = magnitude & ((1u64 << drop) - 1);
        if remainder == 0 {
            return Some(0);
        }
        return Some(f32_from_parts(remainder, exponent - 23));
    }
    if exponent <= -26 {
        return Some(0x3f80_0000);
    }
    let drop = (23 - exponent) as u32;
    let remainder = magnitude & ((1u64 << drop) - 1);
    if remainder == 0 {
        return Some(0);
    }
    Some(f32_from_parts((1u64 << drop) - remainder, exponent - 23))
}

/// Guide 12.8 binary32 binary significant (printed page 148). Infinities pass
/// through; zeros keep their sign; NaN is outside the domain.
fn f32_frexp_mant(bits: u32) -> Option<u32> {
    let sign = bits & 0x8000_0000;
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return (fraction == 0).then_some(bits);
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return Some(bits);
        }
        let mut significand = fraction;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
        }
        return Some(sign | (126 << 23) | (significand & 0x7f_ffff));
    }
    Some(sign | (126 << 23) | fraction)
}

/// Guide 12.8 binary32 free exponent (printed page 148), zero for zero,
/// infinity and NaN.
fn f32_frexp_exp(bits: u32) -> u32 {
    let raw_exp = (bits >> 23) & 0xff;
    let fraction = bits & 0x7f_ffff;
    if raw_exp == 0xff {
        return 0;
    }
    if raw_exp == 0 {
        if fraction == 0 {
            return 0;
        }
        let mut significand = fraction;
        let mut shift = 0i32;
        while significand & 0x80_0000 == 0 {
            significand <<= 1;
            shift += 1;
        }
        return (-125 - shift) as u32;
    }
    (raw_exp as i32 - 126) as u32
}

fn i4_to_f32_bits(value: u32) -> u32 {
    const TABLE: [u32; 16] = [
        0x0000_0000,
        0x3d80_0000,
        0x3e00_0000,
        0x3e40_0000,
        0x3e80_0000,
        0x3ea0_0000,
        0x3ec0_0000,
        0x3ee0_0000,
        0xbf00_0000,
        0xbee0_0000,
        0xbec0_0000,
        0xbea0_0000,
        0xbe80_0000,
        0xbe40_0000,
        0xbe00_0000,
        0xbd80_0000,
    ];
    TABLE[(value & 0xf) as usize]
}

fn u16_to_f16_bits(value: u16) -> u16 {
    f32_to_f16_bits(f32::from(value).to_bits()).expect("a 16-bit integer is not NaN")
}

fn i16_to_f16_bits(value: i16) -> u16 {
    f32_to_f16_bits(f32::from(value).to_bits()).expect("a 16-bit integer is not NaN")
}

/// Guide 12.8 binary32 rounding of S0 to an integral value.
///
/// The value is split into sign, integer significand and power of two, the
/// integer part and the discarded remainder are compared with half a unit, and
/// the rounded magnitude is encoded again. Subnormal inputs are read as their
/// exact values (MODE.FP_DENORM single-precision input denormals allowed, the
/// pinned ABI mode). RNDNE follows the guide's "round-to-nearest-even
/// semantics" (IEEE 754 roundTiesToEven), so a zero result keeps the sign of
/// S0. Refused (`None`): every NaN, whose result the guide leaves to MODE.IEEE
/// and MODE.DX10_CLAMP.
fn round_f32(kind: VectorUnary, s0: u32) -> Option<u32> {
    let negative = s0 >> 31 == 1;
    let biased = (s0 >> 23) & 0xff;
    let fraction = s0 & 0x007f_ffff;
    if biased == 0xff {
        // Infinity is integral; NaN is refused.
        return (fraction == 0).then_some(s0);
    }
    // |S0| = significand * 2^(power), exactly.
    let (significand, power) = if biased == 0 {
        (u64::from(fraction), -149_i32)
    } else {
        (u64::from(fraction | 0x0080_0000), biased as i32 - 150)
    };
    if power >= 0 {
        return Some(s0);
    }
    let shift = power.unsigned_abs().min(63);
    let whole = significand >> shift;
    let remainder = significand - (whole << shift);
    let half = 1_u64 << (shift - 1);
    let up = match kind {
        VectorUnary::Truncate => false,
        VectorUnary::Ceiling => !negative && remainder != 0,
        VectorUnary::Floor => negative && remainder != 0,
        _ => remainder > half || (remainder == half && whole % 2 == 1),
    };
    let magnitude = whole + u64::from(up);
    let sign = s0 & 0x8000_0000;
    if magnitude == 0 {
        return Some(sign);
    }
    // At most 2^24, so the conversion is exact.
    Some(sign | (magnitude as f32).to_bits())
}
