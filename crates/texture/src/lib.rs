// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic texture layout for original fixtures.
//!
//! Each array layer stores its mip levels consecutively. Each level stores
//! row-major 2×2 tiles of BC1 blocks. Edge tiles have full storage, including
//! padding blocks. This layout is defined by Xenora's fixtures.

// NEON intrinsics are unsafe calls confined to the few `#[allow(unsafe_code)]`
// vector kernels (BC7 interpolation, block palette gathers); everything else
// stays safe code.
#![deny(unsafe_code)]

mod bc;

mod bc6h;

mod bc7;

mod footprint;

pub mod sampler;

mod tiled_bc;

pub mod tiling;

mod upload;

pub use bc::{
    decode_bc2, decode_bc3, decode_bc3_rgba8, decode_bc4_snorm, decode_bc4_snorm_r8,
    decode_bc4_unorm, decode_bc4_unorm_r8, decode_bc5_snorm, decode_bc5_snorm_rg8,
    decode_bc5_unorm, decode_bc5_unorm_rg8,
};

pub use bc6h::{
    BC6H_SUPPORTED_MODES, Bc6hError, bc6h_mode, decode_bc6h_sfloat, decode_bc6h_ufloat,
};

pub use bc7::{BC7_SUPPORTED_MODES, bc7_mode, decode_bc7, decode_bc7_rgba8};

pub use footprint::{
    BcCopyAlignment, BcFootprint, BcFormat, BcTextureDesc, BcTextureLayout, PackedBcUpload,
};

pub use sampler::{
    AddressMode, BorderColor, FilterMode, SamplerDesc, SamplerError, TextureMetadata,
};

pub use tiled_bc::{
    TiledBcFootprint, TiledBcSubresource, TiledBcTextureDesc, TiledBcTextureLayout, TiledBcUpload,
};

pub use tiling::{
    DdsPlatformMarker, ElementLayout, RuntimeTextureLayout, SwizzleMode, TextureUsageFlags,
    TiledSurfaceDesc, TiledSurfaceLayout, detile_to_linear, tile_from_linear,
};

pub use upload::{
    Bc1Subresource, Bc1Upload, Bc1UploadDesc, BcAlphaFormat, BcAlphaUpload, BcAlphaUploadDesc,
    BcChannelFormat, BcChannelUpload, BcChannelUploadDesc, BptcFormat, BptcUpload, BptcUploadDesc,
};

const BLOCK_BYTES: usize = 8;

const TILE_BLOCKS: usize = 2;

const TILE_ROW_BYTES: usize = TILE_BLOCKS * BLOCK_BYTES;

const TILE_BYTES: usize = TILE_BLOCKS * TILE_ROW_BYTES;

#[derive(Debug, PartialEq, Eq)]

pub enum TextureError {
    InvalidLayout,
    SizeOverflow,
    OutOfBounds,
    InvalidByteLength,
    AllocationFailed,
}

#[derive(Debug)]

pub struct TiledBc1<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
    mips: u32,
    layers: usize,
    layer_bytes: usize,
    /// Byte offset of each mip level within one layer, computed once at
    /// construction so per-block readers never re-walk the mip chain.
    mip_offsets: Vec<usize>,
}

impl<'a> TiledBc1<'a> {
    pub fn new(
        bytes: &'a [u8],
        width: usize,
        height: usize,
        mips: u32,
        layers: usize,
    ) -> Result<Self, TextureError> {
        let max_mips = usize::BITS - width.max(height).leading_zeros();
        if width == 0 || height == 0 || layers == 0 || mips == 0 || mips > max_mips {
            return Err(TextureError::InvalidLayout);
        }
        let mut mip_offsets = Vec::new();
        mip_offsets
            .try_reserve_exact(mips as usize)
            .map_err(|_| TextureError::AllocationFailed)?;
        let mut layer_bytes = 0usize;
        for mip in 0..mips {
            mip_offsets.push(layer_bytes);
            layer_bytes = layer_bytes
                .checked_add(mip_bytes(width, height, mip)?)
                .ok_or(TextureError::SizeOverflow)?;
        }
        let size = layer_bytes
            .checked_mul(layers)
            .ok_or(TextureError::SizeOverflow)?;
        if size != bytes.len() {
            return Err(TextureError::InvalidByteLength);
        }
        Ok(Self {
            bytes,
            width,
            height,
            mips,
            layers,
            layer_bytes,
            mip_offsets,
        })
    }

    /// Returns the logical texel dimensions of an existing mip level.
    pub fn mip_extent(&self, mip: u32) -> Result<(usize, usize), TextureError> {
        if mip >= self.mips {
            return Err(TextureError::OutOfBounds);
        }
        Ok(((self.width >> mip).max(1), (self.height >> mip).max(1)))
    }

    /// Copies one subresource as tightly packed row-major BC1 block rows.
    /// Padded tile slots are excluded, including at partial texel blocks.
    pub fn linearize(&self, layer: usize, mip: u32) -> Result<Vec<u8>, TextureError> {
        if layer >= self.layers || mip >= self.mips {
            return Err(TextureError::OutOfBounds);
        }
        let (width, height) = mip_blocks(self.width, self.height, mip);
        let base = self.mip_base(layer, mip)?;
        let tiles_x = width.div_ceil(TILE_BLOCKS);
        let tile_row_stride = tiles_x * TILE_BYTES;
        let full_tiles = width / TILE_BLOCKS;
        let edge_bytes = (width % TILE_BLOCKS) * BLOCK_BYTES;
        let mut blocks = Vec::new();
        // Construction checked the larger, padded byte count.
        blocks
            .try_reserve_exact(width * height * BLOCK_BYTES)
            .map_err(|_| TextureError::AllocationFailed)?;
        // Construction requires the exact padded length, so each tile-row span
        // is in bounds and can be bounds-checked once per tile row; the
        // chunks_exact iterator then yields each tile without index arithmetic.
        for tile_row in 0..height.div_ceil(TILE_BLOCKS) {
            let row_start = base + tile_row * tile_row_stride;
            let span = &self.bytes[row_start..row_start + tiles_x * TILE_BYTES];
            let (full_span, edge_span) = span.split_at(full_tiles * TILE_BYTES);
            let rows_here = (height - tile_row * TILE_BLOCKS).min(TILE_BLOCKS);
            for local_y in 0..rows_here {
                let within = local_y * TILE_ROW_BYTES;
                for tile in full_span.as_chunks::<TILE_BYTES>().0 {
                    blocks.extend_from_slice(&tile[within..within + TILE_ROW_BYTES]);
                }
                if edge_bytes != 0 {
                    blocks.extend_from_slice(&edge_span[within..within + edge_bytes]);
                }
            }
        }
        Ok(blocks)
    }

    /// Reads a block by its logical block coordinates, excluding tile padding.
    pub fn block(
        &self,
        layer: usize,
        mip: u32,
        x: usize,
        y: usize,
    ) -> Result<[u8; BLOCK_BYTES], TextureError> {
        if layer >= self.layers || mip >= self.mips {
            return Err(TextureError::OutOfBounds);
        }
        let (width, height) = mip_blocks(self.width, self.height, mip);
        if x >= width || y >= height {
            return Err(TextureError::OutOfBounds);
        }
        let base = self.mip_base(layer, mip)?;
        // Construction checked the full padded size for every level and layer.
        let tile = (y / TILE_BLOCKS) * width.div_ceil(TILE_BLOCKS) + x / TILE_BLOCKS;
        let within_tile = (y % TILE_BLOCKS) * TILE_BLOCKS + x % TILE_BLOCKS;
        let offset = base + tile * TILE_BYTES + within_tile * BLOCK_BYTES;
        self.bytes
            .get(offset..offset + BLOCK_BYTES)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(TextureError::InvalidByteLength)
    }

    fn mip_base(&self, layer: usize, mip: u32) -> Result<usize, TextureError> {
        // Construction checked the total span, so this product stays in bounds.
        let within_layer = self
            .mip_offsets
            .get(mip as usize)
            .copied()
            .ok_or(TextureError::OutOfBounds)?;
        Ok(layer * self.layer_bytes + within_layer)
    }
}

fn mip_blocks(width: usize, height: usize, mip: u32) -> (usize, usize) {
    (
        (width >> mip).max(1).div_ceil(4),
        (height >> mip).max(1).div_ceil(4),
    )
}

fn mip_bytes(width: usize, height: usize, mip: u32) -> Result<usize, TextureError> {
    let (width, height) = mip_blocks(width, height, mip);
    width
        .div_ceil(TILE_BLOCKS)
        .checked_mul(height.div_ceil(TILE_BLOCKS))
        .and_then(|tiles| tiles.checked_mul(TILE_BYTES))
        .ok_or(TextureError::SizeOverflow)
}

/// Expands a BC1 block to 16 row-major RGBA8 texels using integer interpolation.
///
/// See Microsoft's Direct3D 10 documentation for the BC1 palette and indices.
pub fn decode_bc1(block: [u8; BLOCK_BYTES]) -> [[u8; 4]; 16] {
    let [a, b, c, d, i, j, k, l] = block;
    let first = u16::from_le_bytes([a, b]);
    let second = u16::from_le_bytes([c, d]);
    let mut palette = [rgb565(first), rgb565(second), [0; 4], [0; 4]];
    let opaque = first > second;
    for channel in 0..3 {
        let a = u16::from(palette[0][channel]);
        let b = u16::from(palette[1][channel]);
        if opaque {
            palette[2][channel] = ((2 * a + b) / 3) as u8;
            palette[3][channel] = ((a + 2 * b) / 3) as u8;
        } else {
            palette[2][channel] = ((a + b) / 2) as u8;
        }
    }
    palette[2][3] = 255;
    if opaque {
        palette[3][3] = 255;
    }
    let indices = u32::from_le_bytes([i, j, k, l]);
    bc::gather4(&palette, indices)
}

/// Expands tightly packed 4×4 blocks to row-major RGBA8 texels, clipping
/// texels outside `width` × `height` at partial edge blocks. The input must
/// hold exactly `ceil(width / 4) * ceil(height / 4)` blocks.
pub(crate) fn expand_blocks_to_rgba8<const BLOCK: usize>(
    bytes: &[u8],
    width: usize,
    height: usize,
    decode: fn([u8; BLOCK]) -> [[u8; 4]; 16],
) -> Result<Vec<u8>, TextureError> {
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
        .and_then(|texels| texels.checked_mul(4))
        .ok_or(TextureError::SizeOverflow)?;
    let mut texels = Vec::new();
    texels
        .try_reserve_exact(out_len)
        .map_err(|_| TextureError::AllocationFailed)?;
    texels.resize(out_len, 0);
    for (block_index, block) in bytes.as_chunks::<BLOCK>().0.iter().enumerate() {
        let decoded = decode(*block);
        let (bx, by) = (
            (block_index % blocks_wide) * 4,
            (block_index / blocks_wide) * 4,
        );
        if bx + 4 <= width && by + 4 <= height {
            // Interior block: each texel row is one contiguous 16-byte span,
            // so only the row origin needs the index arithmetic.
            for row in 0..4 {
                let at = ((by + row) * width + bx) * 4;
                texels[at..at + 16].copy_from_slice(decoded[row * 4..row * 4 + 4].as_flattened());
            }
        } else {
            for (i, texel) in decoded.iter().enumerate() {
                let (x, y) = (bx + i % 4, by + i / 4);
                if x < width && y < height {
                    let at = (y * width + x) * 4;
                    texels[at..at + 4].copy_from_slice(texel);
                }
            }
        }
    }
    Ok(texels)
}

fn rgb565(color: u16) -> [u8; 4] {
    let r = ((color >> 11) & 31) as u8;
    let g = ((color >> 5) & 63) as u8;
    let b = (color & 31) as u8;
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
        255,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_edges_and_mips_across_layers() {
        // 9×5 has 3×2 logical blocks in two tiles, followed by a 4×2
        // mip in one tile. Repeating byte values identify physical slots.
        let bytes: Vec<_> = (0..24).flat_map(|marker| [marker; 8]).collect();
        let tex = TiledBc1::new(&bytes, 9, 5, 2, 2).unwrap();
        assert_eq!(tex.block(0, 0, 1, 1), Ok([3; 8]));
        assert_eq!(tex.block(0, 0, 2, 1), Ok([6; 8]));
        assert_eq!(tex.block(0, 1, 0, 0), Ok([8; 8]));
        assert_eq!(tex.block(1, 0, 0, 0), Ok([12; 8]));
        assert_eq!(tex.block(1, 1, 0, 0), Ok([20; 8]));
        assert_eq!(tex.block(0, 0, 3, 0), Err(TextureError::OutOfBounds));
        assert_eq!(tex.block(0, 2, 0, 0), Err(TextureError::OutOfBounds));
        assert_eq!(tex.block(2, 0, 0, 0), Err(TextureError::OutOfBounds));
        assert_eq!(tex.mip_extent(1), Ok((4, 2)));
        let logical_blocks = [[12; 8], [13; 8], [16; 8], [14; 8], [15; 8], [18; 8]];
        assert_eq!(tex.linearize(1, 0).unwrap(), logical_blocks.as_flattened());
        assert_eq!(tex.linearize(1, 1).unwrap(), [20; 8]);
        assert_eq!(tex.linearize(2, 0), Err(TextureError::OutOfBounds));
        assert_eq!(tex.linearize(0, 2), Err(TextureError::OutOfBounds));
    }

    #[test]
    fn rejects_truncation_invalid_mips_and_overflow() {
        assert_eq!(
            TiledBc1::new(&[0; 31], 4, 4, 1, 1).unwrap_err(),
            TextureError::InvalidByteLength
        );
        assert_eq!(
            TiledBc1::new(&[], 1, 1, 2, 1).unwrap_err(),
            TextureError::InvalidLayout
        );
        assert_eq!(
            TiledBc1::new(&[], usize::MAX, usize::MAX, 1, 1).unwrap_err(),
            TextureError::SizeOverflow
        );
    }

    #[test]
    fn advances_to_the_next_tile_row() {
        let bytes: Vec<_> = (0..16).flat_map(|marker| [marker; 8]).collect();
        let texture = TiledBc1::new(&bytes, 9, 9, 1, 1).unwrap();
        assert_eq!(texture.block(0, 0, 0, 2), Ok([8; 8]));
        assert_eq!(texture.block(0, 0, 2, 2), Ok([12; 8]));
    }

    #[test]
    fn linearizes_odd_tile_edges_in_each_layer() {
        // A 21×21 texture uses 9, 4 and 1 tiles across the three mips.
        // Mip 1 is 10×10 texels, so only nine of its sixteen slots are logical.
        let block = |slot: u8| [slot, 1, 2, 3, 4, 5, 6, !slot];
        let bytes: Vec<_> = (0..112).flat_map(block).collect();
        let texture = TiledBc1::new(&bytes, 21, 21, 3, 2).unwrap();
        for (layer, first_slot) in [(0, 36), (1, 92)] {
            let expected: Vec<_> = [0, 1, 4, 2, 3, 6, 8, 9, 12]
                .into_iter()
                .flat_map(|slot| block(first_slot + slot))
                .collect();
            assert_eq!(texture.linearize(layer, 1).unwrap(), expected);
            let last_mip: Vec<_> = (16..20).flat_map(|slot| block(first_slot + slot)).collect();
            assert_eq!(texture.linearize(layer, 2).unwrap(), last_mip);
        }
    }

    #[test]
    fn decodes_opaque_and_transparent_bc1_palettes() {
        let opaque = decode_bc1([0, 0xf8, 31, 0, 0xe4, 0xe4, 0xe4, 0xe4]);
        let transparent = decode_bc1([31, 0, 0, 0xf8, 0xe4, 0xe4, 0xe4, 0xe4]);
        assert_eq!(
            opaque.as_slice(),
            [
                [255, 0, 0, 255],
                [0, 0, 255, 255],
                [170, 0, 85, 255],
                [85, 0, 170, 255]
            ]
            .repeat(4)
        );
        assert_eq!(
            transparent.as_slice(),
            [
                [0, 0, 255, 255],
                [255, 0, 0, 255],
                [127, 0, 127, 255],
                [0; 4]
            ]
            .repeat(4)
        );
    }

    #[test]
    fn decodes_a_block_from_a_selected_layer_and_mip() {
        let mut bytes = [0; 128];
        // A 5×5 layer has one 32-byte tile per mip. Layer 1, mip 1
        // starts at byte 96. Only that block is filled with opaque green.
        bytes[96..104].copy_from_slice(&[224, 7, 0, 0, 0, 0, 0, 0]);
        let texture = TiledBc1::new(&bytes, 5, 5, 2, 2).unwrap();
        assert_eq!(
            decode_bc1(texture.block(1, 1, 0, 0).unwrap()),
            [[0, 255, 0, 255]; 16]
        );
    }
}
