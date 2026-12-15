// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU block decoders for BC2, BC3, BC4 and BC5.
//!
//! Sources (public): Microsoft, "Texture Block Compression in Direct3D 11"
//! (sections BC2, BC3, BC4, BC5) and "Block Compression (Direct3D 10)"; Khronos
//! Data Format Specification 1.3, sections "S3TC compressed texture image
//! formats" and "RGTC compressed texture image formats".
//!
//! Colour blocks of BC2 and BC3 always use the four-colour interpolation,
//! whatever the order of their endpoints (Khronos, "S3TC compressed texture
//! image formats", DXT3/DXT5 subsections; the BC1 three-colour/alpha mode does
//! not apply). Texels are row-major, texel 0 at the top-left.
//!
//! Rounding: every interpolated value uses integer division that truncates
//! toward zero (the same rule `decode_bc1` uses). For unsigned values that is
//! floor. BC2 alpha nibbles expand as `v * 17`. The specifications define the
//! interpolation in real numbers; truncation is this crate's integer choice.
//!
//! SNORM: the specification maps both -128 and -127 to -1.0. Endpoints are
//! compared as the stored signed bytes; for interpolation -128 is treated as
//! -127. Output bytes are the stored endpoint bytes for indices 0 and 1 (so
//! -128 is preserved, not rewritten) and -127 / 127 for the fixed values.

use super::{TextureError, rgb565};

/// Loads the 48-bit little-endian index field of an 8-byte BC4/BC5 channel
/// block (bytes 2..8) once, so every texel is a shift and mask on a register
/// instead of a rebuild of the packed bits.
fn index_bits(block: &[u8; 8]) -> u64 {
    u64::from_le_bytes(*block) >> 16
}

fn unorm_palette(a0: u8, a1: u8) -> [u8; 8] {
    let (x, y) = (u16::from(a0), u16::from(a1));
    let mut p = [a0, a1, 0, 0, 0, 0, 0, 255];
    if a0 > a1 {
        for k in 1..=6u16 {
            p[(k + 1) as usize] = (((7 - k) * x + k * y) / 7) as u8;
        }
    } else {
        for k in 1..=4u16 {
            p[(k + 1) as usize] = (((5 - k) * x + k * y) / 5) as u8;
        }
        p[6] = 0;
    }
    p
}

fn snorm_palette(a0: i8, a1: i8) -> [i8; 8] {
    let x = i16::from(a0).max(-127);
    let y = i16::from(a1).max(-127);
    let mut p = [a0, a1, 0, 0, 0, 0, 0, 0];
    if a0 > a1 {
        for k in 1..=6i16 {
            p[(k + 1) as usize] = (((7 - k) * x + k * y) / 7) as i8;
        }
    } else {
        for k in 1..=4i16 {
            p[(k + 1) as usize] = (((5 - k) * x + k * y) / 5) as i8;
        }
        p[6] = -127;
        p[7] = 127;
    }
    p
}

fn unorm_block(block: &[u8; 8]) -> [u8; 16] {
    let p = unorm_palette(block[0], block[1]);
    let bits = index_bits(block);
    std::array::from_fn(|t| p[((bits >> (3 * t)) & 7) as usize])
}

fn snorm_block(block: &[u8; 8]) -> [i8; 16] {
    let p = snorm_palette(block[0] as i8, block[1] as i8);
    let bits = index_bits(block);
    std::array::from_fn(|t| p[((bits >> (3 * t)) & 7) as usize])
}

/// Decodes a BC4 UNORM block to 16 row-major red values.
pub fn decode_bc4_unorm(block: [u8; 8]) -> [u8; 16] {
    unorm_block(&block)
}

/// Decodes a BC4 SNORM block to 16 row-major signed red values.
pub fn decode_bc4_snorm(block: [u8; 8]) -> [i8; 16] {
    snorm_block(&block)
}

/// Decodes a BC5 UNORM block; each texel is `[red, green]` (first 8 bytes red).
pub fn decode_bc5_unorm(block: [u8; 16]) -> [[u8; 2]; 16] {
    let (r, g) = block.split_at(8);
    let r = unorm_block(r.try_into().unwrap());
    let g = unorm_block(g.try_into().unwrap());
    std::array::from_fn(|t| [r[t], g[t]])
}

/// Decodes a BC5 SNORM block; each texel is `[red, green]`.
pub fn decode_bc5_snorm(block: [u8; 16]) -> [[i8; 2]; 16] {
    let (r, g) = block.split_at(8);
    let r = snorm_block(r.try_into().unwrap());
    let g = snorm_block(g.try_into().unwrap());
    std::array::from_fn(|t| [r[t], g[t]])
}

/// Expands tightly packed BC4/BC5 blocks to row-major channel values,
/// clipping texels outside `width` × `height` at partial edge blocks. The
/// input must hold exactly `ceil(width / 4) * ceil(height / 4)` blocks.
fn expand_channel_blocks<const BLOCK: usize, const CHANNELS: usize, T: Copy + Default>(
    bytes: &[u8],
    width: usize,
    height: usize,
    decode: impl Fn([u8; BLOCK]) -> [[T; CHANNELS]; 16],
) -> Result<Vec<T>, TextureError> {
    if width == 0 || height == 0 {
        return Err(TextureError::InvalidLayout);
    }
    let blocks_wide = width.div_ceil(4);
    let blocks_high = height.div_ceil(4);
    let expected = blocks_wide
        .checked_mul(blocks_high)
        .and_then(|blocks| blocks.checked_mul(BLOCK))
        .ok_or(TextureError::SizeOverflow)?;
    if bytes.len() != expected {
        return Err(TextureError::InvalidByteLength);
    }
    let out_len = width
        .checked_mul(height)
        .and_then(|texels| texels.checked_mul(CHANNELS))
        .ok_or(TextureError::SizeOverflow)?;
    let mut texels = Vec::new();
    texels
        .try_reserve_exact(out_len)
        .map_err(|_| TextureError::AllocationFailed)?;
    texels.resize(out_len, T::default());
    for (block_index, block) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
        let decoded = decode(*block);
        let (bx, by) = (
            (block_index % blocks_wide) * 4,
            (block_index / blocks_wide) * 4,
        );
        for (i, texel) in decoded.iter().enumerate() {
            let (x, y) = (bx + i % 4, by + i / 4);
            if x < width && y < height {
                let at = (y * width + x) * CHANNELS;
                texels[at..at + CHANNELS].copy_from_slice(texel);
            }
        }
    }
    Ok(texels)
}

/// Expands one tightly packed BC4 UNORM level (DXGI_FORMAT_BC4_UNORM, 80)
/// to row-major R8 values. Partial edge blocks are clipped to
/// `width` × `height`; the byte count must match the packed block grid.
pub fn decode_bc4_unorm_r8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<u8>, TextureError> {
    expand_channel_blocks(bytes, width, height, |block| {
        decode_bc4_unorm(block).map(|v| [v])
    })
}

/// Expands one tightly packed BC4 SNORM level (DXGI_FORMAT_BC4_SNORM, 81)
/// to row-major signed R8 values.
pub fn decode_bc4_snorm_r8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<i8>, TextureError> {
    expand_channel_blocks(bytes, width, height, |block| {
        decode_bc4_snorm(block).map(|v| [v])
    })
}

/// Expands one tightly packed BC5 UNORM level (DXGI_FORMAT_BC5_UNORM, 83)
/// to row-major RG8 values (red block first, then green, per 16-byte block).
pub fn decode_bc5_unorm_rg8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<u8>, TextureError> {
    expand_channel_blocks(bytes, width, height, decode_bc5_unorm)
}

/// Expands one tightly packed BC5 SNORM level (DXGI_FORMAT_BC5_SNORM, 84)
/// to row-major signed RG8 values.
pub fn decode_bc5_snorm_rg8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<i8>, TextureError> {
    expand_channel_blocks(bytes, width, height, decode_bc5_snorm)
}

/// Four-colour BC1-style palette, forced regardless of endpoint order.
fn colour_block(block: &[u8; 8]) -> [[u8; 4]; 16] {
    let first = u16::from_le_bytes([block[0], block[1]]);
    let second = u16::from_le_bytes([block[2], block[3]]);
    let mut p = [rgb565(first), rgb565(second), [255; 4], [255; 4]];
    for c in 0..3 {
        let a = u16::from(p[0][c]);
        let b = u16::from(p[1][c]);
        p[2][c] = ((2 * a + b) / 3) as u8;
        p[3][c] = ((a + 2 * b) / 3) as u8;
    }
    let bits = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    std::array::from_fn(|t| p[((bits >> (2 * t)) & 3) as usize])
}

/// Decodes a BC2 block to 16 row-major RGBA8 texels (explicit 4-bit alpha).
pub fn decode_bc2(block: [u8; 16]) -> [[u8; 4]; 16] {
    let mut out = colour_block(block[8..].try_into().unwrap());
    // Two texels per byte, low nibble first (`b >> 4` is already within 0..16).
    for (pair, &byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(block[..8].iter()) {
        pair[0][3] = (byte & 15) * 17;
        pair[1][3] = (byte >> 4) * 17;
    }
    out
}

/// Expands one tightly packed BC3 level (DXGI_FORMAT_BC3_UNORM, 77) to
/// row-major RGBA8 texels. Partial edge blocks are clipped to
/// `width` × `height`; the byte count must match the packed block grid.
pub fn decode_bc3_rgba8(
    bytes: &[u8],
    width: usize,
    height: usize,
) -> Result<Vec<u8>, TextureError> {
    super::expand_blocks_to_rgba8(bytes, width, height, decode_bc3)
}

/// Decodes a BC3 block to 16 row-major RGBA8 texels (interpolated alpha).
pub fn decode_bc3(block: [u8; 16]) -> [[u8; 4]; 16] {
    let mut out = colour_block(block[8..].try_into().unwrap());
    let alpha = unorm_block(block[..8].try_into().unwrap());
    for (px, a) in out.iter_mut().zip(alpha) {
        px[3] = a;
    }
    out
}
