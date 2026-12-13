/// PHOENIX_V70_FMT10: unpack packed R10G10B10A2 texels to RGBA8 bytes
/// (10-bit channels renormalized to 8 bits; the 2-bit alpha expands by 85).
/// PHOENIX_V70_FMT10: convert R16G16B16A16_FLOAT texels to RGBA8 bytes
/// (half floats clamped to [0,1] and rounded to the nearest byte).
pub fn decode_rgba16f_rgba8(bytes: &[u8]) -> Vec<u8> {
    decode_rgba16f_rgba8_fast(bytes)
}

/// RGBA16F texels to RGBA8 bytes with the NEON fast path when the host
/// reports FP16 + Advanced SIMD, otherwise the scalar reference below.
/// For `graphics/presentation.rs` wiring: same signature and byte-exact
/// semantics as [`decode_rgba16f_rgba8_scalar`] (callers may use either).
///
/// Rounding is half-up: `clamp(v, 0, 1) * 255 + 0.5` truncated toward
/// zero, applied as separate multiply and add steps (no fused
/// multiply-add), after an exact binary16-to-binary32 conversion.
/// `+Inf` maps to 255, `-Inf` and `NaN` map to 0. A trailing partial
/// texel (fewer than 8 input bytes) is ignored, as in the scalar path.
pub(crate) fn decode_rgba16f_rgba8_fast(bytes: &[u8]) -> Vec<u8> {
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if std::arch::is_aarch64_feature_detected!("fp16")
        && std::arch::is_aarch64_feature_detected!("neon")
    {
        // SAFETY: both features were just detected on this host; the
        // NEON body only reads `bytes` within its length (whole 8-byte
        // texels, plus one scalar texel for an odd texel count).
        return unsafe { decode_rgba16f_rgba8_neon(bytes) };
    }
    decode_rgba16f_rgba8_scalar(bytes)
}

/// Scalar reference for RGBA16F-to-RGBA8 conversion. Kept as the
/// fallback where NEON FP16 is unavailable, and as the independent
/// oracle the differential test compares the NEON path against.
pub(crate) fn decode_rgba16f_rgba8_scalar(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for px in bytes.as_chunks::<8>().0 {
        for i in 0..4 {
            let h = u16::from_le_bytes([px[2 * i], px[2 * i + 1]]);
            out.push(half_channel_to_unorm8_scalar(h));
        }
    }
    out
}

fn half_to_f32_scalar(h: u16) -> f32 {
    let sign = (h >> 15) & 1 == 1;
    let exp = (h >> 10) & 0x1f;
    let mant = (h & 0x3ff) as f32;
    let v = if exp == 0 {
        mant / 1024.0 * (2f32).powi(-14)
    } else if exp == 31 {
        if mant == 0.0 { f32::INFINITY } else { f32::NAN }
    } else {
        (1.0 + mant / 1024.0) * (2f32).powi(exp as i32 - 15)
    };
    if sign { -v } else { v }
}

fn half_channel_to_unorm8_scalar(h: u16) -> u8 {
    let v = half_to_f32_scalar(h);
    if !v.is_finite() {
        return if v == f32::INFINITY { 255 } else { 0 };
    }
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// NEON RGBA16F-to-RGBA8 conversion, byte-identical to
/// [`decode_rgba16f_rgba8_scalar`]. Eight half channels per iteration:
/// hardware FCVT half-to-single (exact for every binary16 pattern,
/// subnormals included), comparison-blend clamp to [0,1], separate
/// multiply-by-255 and add-0.5 steps, FCVTZS truncation toward zero
/// (`vcvtq_s32_f32`), then explicit non-finite blends (`+Inf` to 255,
/// `-Inf`/`NaN` to 0) so no lane depends on min/max NaN propagation.
/// Rust names the Advanced SIMD target feature `neon`, not `asimd`.
///
/// The caller must have established FP16 and Advanced SIMD support.
/// A trailing odd texel is finished with the scalar helper; trailing
/// bytes short of a whole texel are ignored, as in the scalar path.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "neon,fp16")]
unsafe fn decode_rgba16f_rgba8_neon(bytes: &[u8]) -> Vec<u8> {
    use std::arch::aarch64::*;
    let pixels = bytes.len() / 8;
    let mut out = vec![0u8; pixels * 4];
    let blocks = pixels / 2;
    for block in 0..blocks {
        // SAFETY: `block` ranges over whole 16-byte pairs inside `bytes`;
        // the intrinsic calls below operate only on the loaded lanes.
        let halves = unsafe { vld1q_u16(bytes.as_ptr().add(block * 16) as *const u16) };
        let half8 = vreinterpretq_f16_u16(halves);
        let lanes = [
            (vget_low_f16(half8), block * 8),
            (vget_high_f16(half8), block * 8 + 4),
        ];
        for (half4, dst_at) in lanes {
            let values: float32x4_t = vcvt_f32_f16(half4);
            let one = vdupq_n_f32(1.0);
            let zero = vdupq_n_f32(0.0);
            // Blend clamp (min/max intrinsics are not stable-suitably
            // named on AArch64): NaN comparisons are false, so NaN
            // passes through here and is forced to 0 by the mask below.
            let gt_one: uint32x4_t = vcgtq_f32(values, one);
            let lt_zero: uint32x4_t = vcgtq_f32(zero, values);
            let clamped = vbslq_f32(gt_one, one, vbslq_f32(lt_zero, zero, values));
            // Separate multiply and add (never fused), matching scalar.
            let scaled = vaddq_f32(vmulq_f32(clamped, vdupq_n_f32(255.0)), vdupq_n_f32(0.5));
            // FCVTZS: truncation toward zero with saturation.
            let mut ints: int32x4_t = vcvtq_s32_f32(scaled);
            let pos_inf: uint32x4_t = vceqq_f32(values, vdupq_n_f32(f32::INFINITY));
            ints = vbslq_s32(pos_inf, vdupq_n_s32(255), ints);
            let nan: uint32x4_t = vmvnq_u32(vceqq_f32(values, values));
            let neg_inf: uint32x4_t = vceqq_f32(values, vdupq_n_f32(f32::NEG_INFINITY));
            let to_zero: uint32x4_t = vorrq_u32(nan, neg_inf);
            ints = vbslq_s32(to_zero, vdupq_n_s32(0), ints);
            let mut tmp = [0i32; 4];
            // SAFETY: `tmp` holds exactly the four converted lanes.
            unsafe { vst1q_s32(tmp.as_mut_ptr(), ints) };
            for k in 0..4 {
                out[dst_at + k] = tmp[k] as u8;
            }
        }
    }
    if pixels % 2 == 1 {
        let px = &bytes[(pixels - 1) * 8..pixels * 8];
        for i in 0..4 {
            let h = u16::from_le_bytes([px[2 * i], px[2 * i + 1]]);
            out[(pixels - 1) * 4 + i] = half_channel_to_unorm8_scalar(h);
        }
    }
    out
}

#[cfg(test)]
#[test]
fn phoenix_v70_rgba16f_decode() {
    // 1.0, 0.5, 0.0, -1.0 as half bits, plus a subnormal and inf/nan clamp.
    let h = |v: u16| v.to_le_bytes();
    let mut bytes = Vec::new();
    bytes.extend(h(0x3c00));
    bytes.extend(h(0x3800));
    bytes.extend(h(0x0000));
    bytes.extend(h(0xbc00));
    bytes.extend(h(0x7c00));
    bytes.extend(h(0x7e00));
    bytes.extend(h(0x03ff));
    bytes.extend(h(0x3555));
    assert_eq!(
        decode_rgba16f_rgba8(&bytes),
        vec![255, 128, 0, 0, 255, 0, 0, 85]
    );
    assert_eq!(
        TextureFormat::from_dxgi(10),
        Some(TextureFormat::Rgba16Float)
    );
    assert_eq!(TextureFormat::Rgba16Float.level_size(4, 2), 64);
}

#[cfg(test)]
#[test]
fn phoenix_v70_rgba16f_fast_matches_scalar_all_half_patterns() {
    // Every binary16 pattern, twice over: first as all four channels of
    // one texel each, then as consecutive halves so each NEON lane sees
    // different neighbours. The scalar body is the oracle.
    let mut repeated = Vec::with_capacity(65536 * 8);
    for h in 0u32..=0xffff {
        repeated.extend_from_slice(&(h as u16).to_le_bytes());
        repeated.extend_from_slice(&(h as u16).to_le_bytes());
        repeated.extend_from_slice(&(h as u16).to_le_bytes());
        repeated.extend_from_slice(&(h as u16).to_le_bytes());
    }
    let mut sequential = Vec::with_capacity(65536 * 2);
    for h in 0u32..=0xffff {
        sequential.extend_from_slice(&(h as u16).to_le_bytes());
    }
    // Odd texel count (exercises the scalar tail) plus a partial texel
    // that both paths must ignore.
    let mut odd_tail = sequential[..8 * 3].to_vec();
    odd_tail.extend_from_slice(&[0x12, 0x34, 0x56]);

    for (label, bytes) in [
        ("repeated", repeated.as_slice()),
        ("sequential", sequential.as_slice()),
        ("odd-tail", odd_tail.as_slice()),
        ("empty", [].as_slice()),
    ] {
        let scalar = decode_rgba16f_rgba8_scalar(bytes);
        assert_eq!(
            decode_rgba16f_rgba8_fast(bytes),
            scalar,
            "{label}: dispatcher diverged from scalar"
        );
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        if std::arch::is_aarch64_feature_detected!("fp16")
            && std::arch::is_aarch64_feature_detected!("neon")
        {
            // SAFETY: feature detection above gates this call, as in
            // `decode_rgba16f_rgba8_fast`. Directly calling the NEON
            // body keeps this a NEON check even if dispatch changes.
            let neon = unsafe { decode_rgba16f_rgba8_neon(bytes) };
            assert_eq!(neon, scalar, "{label}: NEON diverged from scalar");
        }
    }
}

/// Row-major RGBA8 texels of a bound texture level.
fn decode_texture(texture: &TextureView<'_>) -> Result<Vec<u8>, GraphicsError> {
    let (width, height) = (texture.width as usize, texture.height as usize);
    if texture.bytes.len() != texture.format.level_size(texture.width, texture.height) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    match texture.format {
        TextureFormat::Rgba8Unorm => Ok(texture.bytes.to_vec()),
        TextureFormat::R8Unorm => Ok(texture.bytes.iter().flat_map(|&r| [r, 0, 0, 255]).collect()),
        TextureFormat::Rgba16Float => Ok(decode_rgba16f_rgba8(texture.bytes)),
        // RG16 texels are two-component floats; the RGBA8 software reference
        // does not invent the missing channels here.
        TextureFormat::Rg16Float => Err(GraphicsError::Unsupported(
            "two-component float (R16G16_FLOAT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg16Unorm => Err(GraphicsError::Unsupported(
            "two-component unorm (R16G16_UNORM) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg32Float => Err(GraphicsError::Unsupported(
            "two-component float (R32G32_FLOAT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R32Float => Err(GraphicsError::Unsupported(
            "single-component float (R32_FLOAT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba32Float => Err(GraphicsError::Unsupported(
            "r32g32b32a32_float texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba32Uint => Err(GraphicsError::Unsupported(
            "r32g32b32a32_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba32Sint => Err(GraphicsError::Unsupported(
            "r32g32b32a32_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba16Unorm => Err(GraphicsError::Unsupported(
            "r16g16b16a16_unorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba16Uint => Err(GraphicsError::Unsupported(
            "r16g16b16a16_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba16Snorm => Err(GraphicsError::Unsupported(
            "r16g16b16a16_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba16Sint => Err(GraphicsError::Unsupported(
            "r16g16b16a16_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg32Uint => Err(GraphicsError::Unsupported(
            "r32g32_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg32Sint => Err(GraphicsError::Unsupported(
            "r32g32_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgb10A2Unorm => Err(GraphicsError::Unsupported(
            "r10g10b10a2_unorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgb10A2Uint => Err(GraphicsError::Unsupported(
            "r10g10b10a2_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba8UnormSrgb => Err(GraphicsError::Unsupported(
            "r8g8b8a8_unorm_srgb texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba8Uint => Err(GraphicsError::Unsupported(
            "r8g8b8a8_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba8Snorm => Err(GraphicsError::Unsupported(
            "r8g8b8a8_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rgba8Sint => Err(GraphicsError::Unsupported(
            "r8g8b8a8_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg16Uint => Err(GraphicsError::Unsupported(
            "r16g16_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg16Snorm => Err(GraphicsError::Unsupported(
            "r16g16_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg16Sint => Err(GraphicsError::Unsupported(
            "r16g16_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R32Sint => Err(GraphicsError::Unsupported(
            "r32_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg8Unorm => Err(GraphicsError::Unsupported(
            "r8g8_unorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg8Uint => Err(GraphicsError::Unsupported(
            "r8g8_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg8Snorm => Err(GraphicsError::Unsupported(
            "r8g8_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::Rg8Sint => Err(GraphicsError::Unsupported(
            "r8g8_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R16Float => Err(GraphicsError::Unsupported(
            "r16_float texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R16Unorm => Err(GraphicsError::Unsupported(
            "r16_unorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R16Uint => Err(GraphicsError::Unsupported(
            "r16_uint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R16Snorm => Err(GraphicsError::Unsupported(
            "r16_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R16Sint => Err(GraphicsError::Unsupported(
            "r16_sint texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R8Snorm => Err(GraphicsError::Unsupported(
            "r8_snorm texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R8Sint => Err(GraphicsError::Unsupported(
            "r8_sint texture sampling in the RGBA8 reference renderer",
        )),
        // The software reference renders RGBA8 only. An integer texel cannot be
        // reinterpreted as colour without inventing a conversion, so sampling a
        // R32_UINT view through this path is an explicit unsupported operation.
        TextureFormat::R32Uint => Err(GraphicsError::Unsupported(
            "integer (R32_UINT) texture sampling in the RGBA8 reference renderer",
        )),
        // R11G11B10 texels are unpacked to float3 by hardware sampling;
        // the RGBA8 software reference does not invent that conversion here.
        TextureFormat::R11G11B10Float => Err(GraphicsError::Unsupported(
            "packed-float (R11G11B10_FLOAT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R8Uint => Err(GraphicsError::Unsupported(
            "integer (R8_UINT) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::R32FloatX8X24Typeless => Err(GraphicsError::Unsupported(
            "typeless depth companion (R32_FLOAT_X8X24) texture sampling in the RGBA8 reference renderer",
        )),
        TextureFormat::X32TypelessG8X24Uint => Err(GraphicsError::Unsupported(
            "stencil plane (X32_TYPELESS_G8X24_UINT) shader load in the RGBA8 reference renderer",
        )),
        TextureFormat::Bc1Unorm => {
            let blocks_wide = width.div_ceil(4);
            let mut texels = vec![0; width * height * 4];
            for (block_index, block) in texture.bytes.as_chunks::<8>().0.iter().enumerate() {
                let decoded = xenora_texture::decode_bc1(*block);
                let (bx, by) = (block_index % blocks_wide * 4, block_index / blocks_wide * 4);
                for (i, texel) in decoded.iter().enumerate() {
                    let (x, y) = (bx + i % 4, by + i / 4);
                    if x < width && y < height {
                        let at = (y * width + x) * 4;
                        texels[at..at + 4].copy_from_slice(texel);
                    }
                }
            }
            Ok(texels)
        }
    }
}
