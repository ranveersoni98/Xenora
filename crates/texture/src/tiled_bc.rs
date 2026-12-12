// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded composition of RDNA 2 tiled BC subresources into mip chains and arrays.
//!
//! The layout is deliberately explicit: array layers are contiguous, mip levels
//! are contiguous inside each layer, and every mip is an independently tiled
//! 2D surface from [`crate::tiling`]. Hardware mip-tail packing and non-zero
//! pipe/bank XOR seeds are outside this bounded model.

use crate::tiling::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
use crate::{BcCopyAlignment, BcFormat, BcTextureDesc, BcTextureLayout, TextureError, mip_blocks};

/// Dimensions, format and RDNA 2 tiling mode of a bounded BC texture array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TiledBcTextureDesc {
    pub width: usize,
    pub height: usize,
    pub mips: u32,
    pub layers: usize,
    pub format: BcFormat,
    pub swizzle: SwizzleMode,
    pub pipe_bank_xor: u32,
}

/// Tiled geometry and storage span of one mip in one layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TiledBcFootprint {
    /// Logical texel width, including a partial edge block.
    pub width: usize,
    /// Logical texel height, including a partial edge block.
    pub height: usize,
    /// Compressed-block width used as the tiling element width.
    pub blocks_x: usize,
    /// Compressed-block height used as the tiling element height.
    pub block_rows: usize,
    /// Byte offset of this tiled subresource in the complete tiled payload.
    pub offset: usize,
    /// Tiled byte length, including edge-tile padding.
    pub tiled_bytes: usize,
    /// Tightly packed linear block bytes, excluding tile and row padding.
    pub linear_bytes: usize,
    /// Validated single-surface tiling geometry.
    pub surface: TiledSurfaceLayout,
}

/// Layer-major composition of independently tiled BC subresources.
#[derive(Debug)]
pub struct TiledBcTextureLayout {
    desc: TiledBcTextureDesc,
    mips: Vec<TiledBcFootprint>,
    layer_stride: usize,
    byte_len: usize,
    linear_layout: BcTextureLayout,
}

impl TiledBcTextureLayout {
    /// Validate a complete mip chain and texture-array layout.
    pub fn new(desc: TiledBcTextureDesc) -> Result<Self, TextureError> {
        let max_mips = usize::BITS - desc.width.max(desc.height).leading_zeros();
        if desc.width == 0
            || desc.height == 0
            || desc.layers == 0
            || desc.mips == 0
            || desc.mips > max_mips
            || desc.pipe_bank_xor != 0
        {
            return Err(TextureError::InvalidLayout);
        }
        let bc_desc = BcTextureDesc {
            width: desc.width,
            height: desc.height,
            mips: desc.mips,
            layers: desc.layers,
            format: desc.format,
        };
        let linear_layout = BcTextureLayout::new(bc_desc, BcCopyAlignment::TIGHT)?;
        let element = ElementLayout::from_bc_format(desc.format)?;
        let mut mips = Vec::new();
        mips.try_reserve_exact(desc.mips as usize)
            .map_err(|_| TextureError::AllocationFailed)?;
        let mut layer_len = 0usize;
        for mip in 0..desc.mips {
            let width = (desc.width >> mip).max(1);
            let height = (desc.height >> mip).max(1);
            let (blocks_x, block_rows) = mip_blocks(desc.width, desc.height, mip);
            let surface = TiledSurfaceLayout::new(TiledSurfaceDesc {
                width: blocks_x,
                height: block_rows,
                element,
                swizzle: desc.swizzle,
                pipe_bank_xor: desc.pipe_bank_xor,
            })?;
            let tiled_bytes = surface.tiled_byte_len();
            let linear_bytes = blocks_x
                .checked_mul(block_rows)
                .and_then(|blocks| blocks.checked_mul(desc.format.block_bytes()))
                .ok_or(TextureError::SizeOverflow)?;
            mips.push(TiledBcFootprint {
                width,
                height,
                blocks_x,
                block_rows,
                offset: layer_len,
                tiled_bytes,
                linear_bytes,
                surface,
            });
            layer_len = layer_len
                .checked_add(tiled_bytes)
                .ok_or(TextureError::SizeOverflow)?;
        }
        let byte_len = layer_len
            .checked_mul(desc.layers)
            .ok_or(TextureError::SizeOverflow)?;
        Ok(Self {
            desc,
            mips,
            layer_stride: layer_len,
            byte_len,
            linear_layout,
        })
    }

    pub fn desc(&self) -> TiledBcTextureDesc {
        self.desc
    }

    /// Exact tiled payload length for every mip of every layer.
    pub fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// Tightly packed linear destination layout used after GPU detiling.
    pub fn linear_layout(&self) -> &BcTextureLayout {
        &self.linear_layout
    }

    /// Return the tiled footprint of one existing subresource.
    pub fn footprint(&self, layer: usize, mip: u32) -> Result<TiledBcFootprint, TextureError> {
        if layer >= self.desc.layers {
            return Err(TextureError::OutOfBounds);
        }
        let mut footprint = *self
            .mips
            .get(mip as usize)
            .ok_or(TextureError::OutOfBounds)?;
        footprint.offset += self.layer_stride * layer;
        Ok(footprint)
    }
}

/// A validated borrowed tiled BC payload.
#[derive(Debug)]
pub struct TiledBcUpload<'a> {
    layout: &'a TiledBcTextureLayout,
    bytes: &'a [u8],
}

/// Borrowed tiled bytes and geometry for one subresource.
#[derive(Debug)]
pub struct TiledBcSubresource<'a> {
    pub bytes: &'a [u8],
    pub footprint: TiledBcFootprint,
}

impl<'a> TiledBcUpload<'a> {
    pub fn new(layout: &'a TiledBcTextureLayout, bytes: &'a [u8]) -> Result<Self, TextureError> {
        if bytes.len() != layout.byte_len() {
            return Err(TextureError::InvalidByteLength);
        }
        Ok(Self { layout, bytes })
    }

    pub fn layout(&self) -> &'a TiledBcTextureLayout {
        self.layout
    }

    /// Borrow the complete tiled payload, including tile padding.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Borrow the tiled span of one subresource. Tile padding is included.
    pub fn subresource(
        &self,
        layer: usize,
        mip: u32,
    ) -> Result<TiledBcSubresource<'a>, TextureError> {
        let footprint = self.layout.footprint(layer, mip)?;
        Ok(TiledBcSubresource {
            bytes: &self.bytes[footprint.offset..footprint.offset + footprint.tiled_bytes],
            footprint,
        })
    }

    /// Independently CPU-linearize one subresource for differential verification.
    pub fn linearize_cpu(&self, layer: usize, mip: u32) -> Result<Vec<u8>, TextureError> {
        let subresource = self.subresource(layer, mip)?;
        subresource
            .footprint
            .surface
            .detile_to_linear(subresource.bytes)
    }

    /// CPU-linearizes one subresource into the first
    /// [`TiledBcFootprint::linear_bytes`] bytes of `out`, so an upload batch
    /// can reuse one destination buffer for every layer and mip instead of
    /// allocating a fresh vector per subresource.
    pub fn linearize_cpu_into(
        &self,
        layer: usize,
        mip: u32,
        out: &mut [u8],
    ) -> Result<(), TextureError> {
        let subresource = self.subresource(layer, mip)?;
        subresource
            .footprint
            .surface
            .detile_into(subresource.bytes, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(swizzle: SwizzleMode) -> TiledBcTextureDesc {
        TiledBcTextureDesc {
            width: 13,
            height: 11,
            mips: 4,
            layers: 2,
            format: BcFormat::Bc1,
            swizzle,
            pipe_bank_xor: 0,
        }
    }

    #[test]
    fn composes_independent_subresources_layer_major() {
        let layout = TiledBcTextureLayout::new(desc(SwizzleMode::Micro256BS)).unwrap();
        assert_eq!(layout.byte_len(), layout.layer_stride * 2);
        let first = layout.footprint(0, 0).unwrap();
        let second_layer = layout.footprint(1, 0).unwrap();
        assert_eq!(first.offset, 0);
        assert_eq!(second_layer.offset, layout.layer_stride);
        assert_eq!(first.width, 13);
        assert_eq!(first.blocks_x, 4);
        assert_eq!(first.block_rows, 3);
        assert_eq!(first.linear_bytes, 4 * 3 * 8);
        assert_eq!(layout.footprint(2, 0), Err(TextureError::OutOfBounds));
        assert_eq!(layout.footprint(0, 4), Err(TextureError::OutOfBounds));
    }

    #[test]
    fn cpu_linearization_roundtrips_every_mip_and_layer() {
        let layout = TiledBcTextureLayout::new(desc(SwizzleMode::Block4KBS)).unwrap();
        let mut tiled = vec![0u8; layout.byte_len()];
        let mut expected = vec![];
        for layer in 0..2 {
            for mip in 0..4 {
                let fp = layout.footprint(layer, mip).unwrap();
                let mut linear = vec![0u8; fp.linear_bytes];
                for (index, byte) in linear.iter_mut().enumerate() {
                    *byte = (index as u8) ^ (layer as u8 * 31) ^ (mip as u8 * 17);
                }
                let packed = fp.surface.tile_from_linear(&linear).unwrap();
                tiled[fp.offset..fp.offset + fp.tiled_bytes].copy_from_slice(&packed);
                expected.push((layer, mip, linear));
            }
        }
        let upload = TiledBcUpload::new(&layout, &tiled).unwrap();
        // One reused destination buffer serves every subresource in the batch.
        let mut reused = vec![0xAAu8; 4096];
        for (layer, mip, linear) in &expected {
            assert_eq!(upload.linearize_cpu(*layer, *mip).unwrap(), *linear);
            upload
                .linearize_cpu_into(*layer, *mip, &mut reused)
                .unwrap();
            assert_eq!(&reused[..linear.len()], linear.as_slice());
        }
        assert_eq!(
            upload.linearize_cpu_into(0, 0, &mut reused[..8]),
            Err(TextureError::InvalidByteLength)
        );
        assert_eq!(
            TiledBcUpload::new(&layout, &tiled[..tiled.len() - 1]).unwrap_err(),
            TextureError::InvalidByteLength
        );
    }

    #[test]
    fn rejects_invalid_compositions() {
        for mutation in [
            TiledBcTextureDesc {
                width: 0,
                ..desc(SwizzleMode::Linear)
            },
            TiledBcTextureDesc {
                height: 0,
                ..desc(SwizzleMode::Linear)
            },
            TiledBcTextureDesc {
                layers: 0,
                ..desc(SwizzleMode::Linear)
            },
            TiledBcTextureDesc {
                mips: 0,
                ..desc(SwizzleMode::Linear)
            },
            TiledBcTextureDesc {
                pipe_bank_xor: 1,
                ..desc(SwizzleMode::Linear)
            },
        ] {
            assert_eq!(
                TiledBcTextureLayout::new(mutation).unwrap_err(),
                TextureError::InvalidLayout
            );
        }
    }
}
