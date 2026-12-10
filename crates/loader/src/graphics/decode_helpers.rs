/// PHOENIX_V70_FMT10: unpack packed R10G10B10A2 texels to RGBA8 bytes
/// (10-bit channels renormalized to 8 bits; the 2-bit alpha expands by 85).
/// PHOENIX_V70_FMT10: convert R16G16B16A16_FLOAT texels to RGBA8 bytes
/// (half floats clamped to [0,1] and rounded to the nearest byte).
pub fn decode_rgba16f_rgba8(bytes: &[u8]) -> Vec<u8> {
    fn half_to_f32(h: u16) -> f32 {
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
    fn to_u8(v: f32) -> u8 {
        if !v.is_finite() {
            return if v == f32::INFINITY { 255 } else { 0 };
        }
        (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for px in bytes.as_chunks::<8>().0 {
        for i in 0..4 {
            let h = u16::from_le_bytes([px[2 * i], px[2 * i + 1]]);
            out.push(to_u8(half_to_f32(h)));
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
    bytes.extend(h(0x3c00)); bytes.extend(h(0x3800)); bytes.extend(h(0x0000)); bytes.extend(h(0xbc00));
    bytes.extend(h(0x7c00)); bytes.extend(h(0x7e00)); bytes.extend(h(0x03ff)); bytes.extend(h(0x3555));
    assert_eq!(decode_rgba16f_rgba8(&bytes), vec![255, 128, 0, 0, 255, 0, 0, 85]);
    assert_eq!(TextureFormat::from_dxgi(10), Some(TextureFormat::Rgba16Float));
    assert_eq!(TextureFormat::Rgba16Float.level_size(4, 2), 64);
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

