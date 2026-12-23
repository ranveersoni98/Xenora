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

#[cfg(test)]
#[test]
fn stencil_x32_view_reads_byte4_of_each_packed_texel() {
    // Hand-built D32S8/X32 texels: [depth dword LE][stencil][3 pad].
    // Depth and padding bytes are all distinct from the stencil byte so
    // a wrong offset fails. Expected values are hand-derived:
    // (0, stencil, 0, 255) per texel.
    let bytes: [u8; 32] = [
        0x00, 0x00, 0x80, 0x3f, 0x00, 0xa1, 0xa2, 0xa3,
        0x00, 0x00, 0x00, 0x00, 0xab, 0xff, 0xff, 0xff,
        0x11, 0x22, 0x33, 0x44, 0xff, 0x00, 0x00, 0x00,
        0xff, 0xff, 0xff, 0xff, 0x17, 0x99, 0x88, 0x77,
    ];
    let expected = vec![
        0, 0x00, 0, 255,
        0, 0xab, 0, 255,
        0, 0xff, 0, 255,
        0, 0x17, 0, 255,
    ];
    assert_eq!(decode_x32_stencil_rgba8(&bytes), expected);
    assert_eq!(
        decode_texture(&TextureView {
            format: TextureFormat::X32TypelessG8X24Uint,
            width: 2,
            height: 2,
            bytes: &bytes,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        }),
        Ok(expected)
    );
    // A trailing partial texel is ignored, like the other decoders.
    assert_eq!(decode_x32_stencil_rgba8(&bytes[..bytes.len() - 3]).len(), 3 * 4);
}

#[cfg(test)]
#[test]
fn stencil_x24_view_reads_top_byte_of_each_packed_texel() {
    // Hand-built X24 texels: [depth low24 LE][stencil in top byte].
    let bytes: [u8; 8] = [0x01, 0x02, 0x03, 0xab, 0xff, 0x00, 0x7f, 0x2a];
    let expected = vec![0, 0xab, 0, 255, 0, 0x2a, 0, 255];
    assert_eq!(decode_x24_stencil_rgba8(&bytes), expected);
    // The same bytes through the reference renderer (DXGI-47 layout
    // sharing the X32 variant; see `stencil_plane_layout`).
    assert_eq!(
        decode_texture(&TextureView {
            format: TextureFormat::X32TypelessG8X24Uint,
            width: 2,
            height: 1,
            bytes: &bytes,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        }),
        Ok(expected)
    );
}

#[cfg(test)]
#[test]
fn a8_unorm_is_named_one_byte_and_samples_as_alpha() {
    // DXGI 65 is A8_UNORM: one byte per texel, sampled as (0,0,0,a).
    assert_eq!(TextureFormat::from_dxgi(65), Some(TextureFormat::A8Unorm));
    assert_eq!(TextureFormat::A8Unorm.level_size(4, 3), 12);
    let bytes = [0u8, 127, 255];
    let expected = vec![0, 0, 0, 0, 0, 0, 0, 127, 0, 0, 0, 255];
    assert_eq!(decode_a8_rgba8(&bytes), expected);
    assert_eq!(
        decode_texture(&TextureView {
            format: TextureFormat::A8Unorm,
            width: 3,
            height: 1,
            bytes: &bytes,
            mip_levels: 1,
            mip_level: 0,
            content_hash: None,
        }),
        Ok(expected)
    );

    // The ordinary committed texture path admits the format and its
    // sampled read keeps the A8 identity and 1-byte level size.
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let shadow = [1u8, 2, 3, 4];
    let handle = g
        .create_committed_standard_texture2d_format(
            device,
            2,
            2,
            TextureFormat::A8Unorm,
            xenora_texture::SwizzleMode::Linear,
            &shadow,
        )
        .unwrap();
    assert_eq!(g.resources.get(&handle).unwrap().dxgi_format, 65);
    assert_eq!(
        g.resources.get(&handle).unwrap().texture_format,
        Some(TextureFormat::A8Unorm)
    );
    let ((format, width, height, sampled), _) = g
        .read_sampled_texture_level_hashed(
            handle,
            &GuestMemory::new(),
            TextureFormat::A8Unorm,
            0,
        )
        .unwrap();
    assert_eq!((format, width, height), (TextureFormat::A8Unorm, 2, 2));
    // The sampled read stays in the texture's own 1-byte A8 layout; the
    // RGBA8 expansion happens when the texels are decoded for a draw.
    assert_eq!(sampled, shadow);
}

#[cfg(test)]
#[test]
fn stencil_plane_format_refusals_and_console_120_absence() {
    // Layout table: DXGI 22 -> byte 4 of 8; DXGI 47 -> byte 3 of 4.
    assert_eq!(TextureFormat::stencil_plane_layout(22), Some((4, 8)));
    assert_eq!(TextureFormat::stencil_plane_layout(47), Some((3, 4)));
    assert_eq!(TextureFormat::stencil_plane_layout(28), None);
    assert_eq!(
        TextureFormat::from_dxgi(22),
        Some(TextureFormat::X32TypelessG8X24Uint)
    );
    // Format-as-texture refusal: X32 is a stencil-plane view format
    // only (mirrors ScarlettMac `TextureInfo::desc`); ordinary formats
    // are unaffected.
    assert!(TextureFormat::X32TypelessG8X24Uint.is_stencil_plane_view_only());
    assert!(!TextureFormat::Rgba8Unorm.is_stencil_plane_view_only());
    match TextureFormat::X32TypelessG8X24Uint.refuse_as_standalone_texture_format() {
        Err(GraphicsError::Unsupported(reason)) => {
            assert!(reason.contains("view format only"), "{reason}");
            assert!(reason.contains("standalone texture"), "{reason}");
        }
        other => panic!("expected Unsupported refusal, got {other:?}"),
    }
    assert!(TextureFormat::Rgba8Unorm.refuse_as_standalone_texture_format().is_ok());
    // Console format 120 has no pc_format mapping in this tree's
    // `from_dxgi` table; it is reported absent rather than invented
    // (the documented DXGI 118 D16_UNORM_S8_UINT pairing in the
    // ScarlettMac #67 diff is not a mapping for console 120).
    assert_eq!(TextureFormat::from_dxgi(120), None);
    assert_eq!(TextureFormat::stencil_plane_layout(120), None);
}

/// Stencil-plane texels to RGBA8 bytes: component 1 (green) carries the
/// stencil byte, the other components are `(0, stencil, 0, 255)`,
/// matching the DXGI/Metal sampled result for a stencil-only view
/// (`(0, G, 0, 1)` as floats). Only the stencil byte of each texel is
/// read; the depth component and any padding are ignored, never
/// reinterpreted as colour. A trailing partial texel is ignored, as in
/// the other decoders in this file.
fn decode_stencil_plane_rgba8(bytes: &[u8], texel_size: usize, stencil_offset: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() / texel_size * 4);
    for texel in bytes.chunks_exact(texel_size) {
        out.extend_from_slice(&[0, texel[stencil_offset], 0, 255]);
    }
    out
}

/// DXGI 22 (`X32_TYPELESS_G8X24_UINT`) stencil-plane texels to RGBA8:
/// 8 bytes per texel, stencil at byte 4 (low byte of the second dword;
/// see [`TextureFormat::stencil_plane_layout`]).
pub fn decode_x32_stencil_rgba8(bytes: &[u8]) -> Vec<u8> {
    decode_stencil_plane_rgba8(bytes, 8, 4)
}

/// DXGI 47 (`X24_TYPELESS_G8_UINT`) stencil-plane texels to RGBA8:
/// 4 bytes per texel, stencil in the top byte (byte 3).
pub fn decode_x24_stencil_rgba8(bytes: &[u8]) -> Vec<u8> {
    decode_stencil_plane_rgba8(bytes, 4, 3)
}

/// Stencil-plane view bytes to RGBA8, selecting the texel layout from
/// the actual byte length: 4 bytes per texel is the DXGI-47 layout
/// (stencil at byte 3), anything else is treated as the 8-byte DXGI-22
/// layout (stencil at byte 4, trailing partial texel ignored). This is
/// the selection the CPU reference renderer and the native sampled
/// paths share, so a stencil sample reads the same green component on
/// every route.
pub fn decode_stencil_view_rgba8(bytes: &[u8], width: u32, height: u32) -> Vec<u8> {
    let texels = (width as usize).checked_mul(height as usize);
    let is_x24 = texels
        .and_then(|n| n.checked_mul(4))
        .is_some_and(|expected| expected == bytes.len())
        && !texels
            .and_then(|n| n.checked_mul(8))
            .is_some_and(|expected| expected == bytes.len());
    if is_x24 {
        decode_x24_stencil_rgba8(bytes)
    } else {
        decode_x32_stencil_rgba8(bytes)
    }
}

/// Row-major RGBA8 expansion of tightly packed A8_UNORM bytes. The single
/// byte of a texel is its alpha, so the sampled value is `(0, 0, 0, a)`.
/// This is what D3D12 returns for an A8 view, and the expansion the native
/// sampled upload applies before handing the texels to Metal, which has no
/// A8 pixel format and stores them in R8 otherwise.
pub fn decode_a8_rgba8(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().flat_map(|&a| [0, 0, 0, a]).collect()
}

/// Row-major RGBA8 texels of a bound texture level.
fn decode_texture(texture: &TextureView<'_>) -> Result<Vec<u8>, GraphicsError> {
    let (width, height) = (texture.width as usize, texture.height as usize);
    // A stencil-plane view reaches here in the DXGI-22 variant even for
    // the 4-byte DXGI-47 texel layout (see
    // `TextureFormat::stencil_plane_layout`); accept either texel size
    // for it and let the arm below dispatch on the actual byte length.
    // Every other format keeps the exact level-size check.
    let x24_stencil_bytes = texture.format == TextureFormat::X32TypelessG8X24Uint
        && width
            .checked_mul(height)
            .and_then(|texels| texels.checked_mul(4))
            .is_some_and(|expected| expected == texture.bytes.len());
    if texture.bytes.len() != texture.format.level_size(texture.width, texture.height)
        && !x24_stencil_bytes
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    match texture.format {
        TextureFormat::Rgba8Unorm => Ok(texture.bytes.to_vec()),
        TextureFormat::R8Unorm => Ok(texture.bytes.iter().flat_map(|&r| [r, 0, 0, 255]).collect()),
        TextureFormat::A8Unorm => Ok(decode_a8_rgba8(texture.bytes)),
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
        // Stencil plane: component 1 (green) is the stencil byte of each
        // packed depth-stencil texel; depth and padding bytes never
        // become colour. The 8-byte form is DXGI 22 (stencil at byte
        // 4); a 4-byte buffer is the DXGI 47 layout sharing this variant
        // (stencil at byte 3, see the length check above).
        TextureFormat::X32TypelessG8X24Uint => Ok(decode_stencil_view_rgba8(
            texture.bytes,
            texture.width,
            texture.height,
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
        TextureFormat::Bc3Unorm => xenora_texture::decode_bc3_rgba8(
            texture.bytes,
            texture.width as usize,
            texture.height as usize,
        )
        .map_err(|_| GraphicsError::InvalidDescriptor),
        TextureFormat::Bc7Unorm => xenora_texture::decode_bc7_rgba8(
            texture.bytes,
            texture.width as usize,
            texture.height as usize,
        )
        .map_err(|_| GraphicsError::InvalidDescriptor),
    }
}
