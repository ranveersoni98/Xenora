// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded RDNA 2 2D texture swizzle addressing and linear detiling.
//!
//! This module computes element byte offsets and converts between 2D linear
//! row-major surfaces and software-modeled RDNA 2 256B, 4KB, and 64KB tiled
//! layouts without pipe/bank hardware fuse XOR (`pipe_bank_xor == 0`).
//! Non-zero `pipe_bank_xor` and hardware `GB_ADDR_CONFIG` pipe/bank equations
//! are explicitly refused with [`TextureError::InvalidLayout`].

use crate::{BcFormat, TextureError};

/// Runtime `D3D12_TEXTURE_LAYOUT` / Xbox `XG_SWIZZLE_MODE` encoding, kept
/// distinct from internal AMD [`SwizzleMode`] and DDS platform markers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeTextureLayout {
    /// `D3D12_TEXTURE_LAYOUT_UNKNOWN` (`0`).
    Unknown,
    /// `D3D12_TEXTURE_LAYOUT_ROW_MAJOR` (`1`).
    RowMajor,
    /// Runtime swizzle layout carrying the public `0x100` prefix (`0x100` = linear).
    RuntimeSwizzle(u32),
}

impl RuntimeTextureLayout {
    pub const RUNTIME_SWIZZLE_PREFIX: u32 = 0x100;

    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Self::Unknown,
            1 => Self::RowMajor,
            other => Self::RuntimeSwizzle(other),
        }
    }

    #[must_use]
    pub const fn raw(self) -> u32 {
        match self {
            Self::Unknown => 0,
            Self::RowMajor => 1,
            Self::RuntimeSwizzle(v) => v,
        }
    }

    /// Returns `true` only when the layout is explicitly linear (`RowMajor` or `0x100`).
    #[must_use]
    pub const fn is_explicit_linear(self) -> bool {
        matches!(
            self,
            Self::RowMajor | Self::RuntimeSwizzle(Self::RUNTIME_SWIZZLE_PREFIX)
        )
    }
}

/// Public DDS platform marker, separate from runtime texture layout flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DdsPlatformMarker {
    XboxOne,
    Scarlett,
}

impl DdsPlatformMarker {
    #[must_use]
    pub const fn fourcc(self) -> [u8; 4] {
        match self {
            Self::XboxOne => *b"XBOX",
            Self::Scarlett => *b"XBSX",
        }
    }
}

/// Texture usage/bind flags separate from layout and swizzle encodings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureUsageFlags(pub u32);

impl TextureUsageFlags {
    pub const SHADER_RESOURCE: Self = Self(0x8);
    pub const RENDER_TARGET: Self = Self(0x20);
    pub const DEPTH_STENCIL: Self = Self(0x40);
    pub const UNORDERED_ACCESS: Self = Self(0x80);
}

/// Bounded RDNA 2 2D surface swizzle mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwizzleMode {
    /// Tight row-major linear layout (`row_pitch = width * bpp`).
    Linear,
    /// 256-byte 2D standard micro-tile (`SW_256B_S`).
    Micro256BS,
    /// 4-KiB 2D standard tile (`SW_4KB_S`).
    Block4KBS,
    /// 64-KiB 2D standard tile (`SW_64KB_S`).
    Block64KBS,
    /// 64-KiB 2D displayable Z-order tile (`SW_64KB_Z`).
    Block64KBZ,
}

impl SwizzleMode {
    const fn log2_tile_bytes(self) -> Option<u32> {
        match self {
            Self::Linear => None,
            Self::Micro256BS => Some(8),
            Self::Block4KBS => Some(12),
            Self::Block64KBS | Self::Block64KBZ => Some(16),
        }
    }

    /// Returns the tile byte size for tiled modes, or `None` for [`Self::Linear`].
    pub const fn tile_bytes(self) -> Option<usize> {
        match self.log2_tile_bytes() {
            Some(shift) => Some(1usize << shift),
            None => None,
        }
    }
}

/// Power-of-two texel or compressed-block byte size supported by RDNA 2 tiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementLayout {
    Bpp1,
    Bpp2,
    Bpp4,
    /// 8 bytes per element (e.g., RGBA16F/RG32 or a 4x4 BC1/BC4 block).
    Bpp8,
    /// 16 bytes per element (e.g., RGBA32F or a 4x4 BC2/BC3/BC5/BC6H/BC7 block).
    Bpp16,
}

impl ElementLayout {
    /// Maps a byte count (`1`, `2`, `4`, `8`, or `16`) to an element layout.
    pub const fn from_bytes(bytes: usize) -> Result<Self, TextureError> {
        match bytes {
            1 => Ok(Self::Bpp1),
            2 => Ok(Self::Bpp2),
            4 => Ok(Self::Bpp4),
            8 => Ok(Self::Bpp8),
            16 => Ok(Self::Bpp16),
            _ => Err(TextureError::InvalidLayout),
        }
    }

    /// Maps a [`BcFormat`] compressed block size (`8` or `16` bytes) to an [`ElementLayout`].
    pub const fn from_bc_format(format: BcFormat) -> Result<Self, TextureError> {
        Self::from_bytes(format.block_bytes())
    }

    /// Returns the size of one element (texel or compressed block) in bytes.
    pub const fn bytes(self) -> usize {
        1usize << self.log2_bytes()
    }

    const fn log2_bytes(self) -> u32 {
        match self {
            Self::Bpp1 => 0,
            Self::Bpp2 => 1,
            Self::Bpp4 => 2,
            Self::Bpp8 => 3,
            Self::Bpp16 => 4,
        }
    }
}

/// Descriptor for one 2D single-subresource surface in elements (texels or compressed blocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TiledSurfaceDesc {
    /// Surface width in elements (texels, or compressed blocks for BC formats).
    pub width: usize,
    /// Surface height in elements (texels, or compressed blocks for BC formats).
    pub height: usize,
    /// Byte size per element.
    pub element: ElementLayout,
    /// Swizzle layout.
    pub swizzle: SwizzleMode,
    /// Hardware pipe/bank XOR seed. Only `0` is accepted; non-zero seeds fail explicitly.
    pub pipe_bank_xor: u32,
}

/// Validated addressing geometry for one 2D surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TiledSurfaceLayout {
    desc: TiledSurfaceDesc,
    x_bits: u32,
    y_bits: u32,
    tile_width: usize,
    tile_height: usize,
    tiles_x: usize,
    tile_bytes: usize,
    tiled_bytes: usize,
    linear_bytes: usize,
}

impl TiledSurfaceLayout {
    /// Validates `desc` and precomputes checked tile counts and byte sizes.
    pub fn new(desc: TiledSurfaceDesc) -> Result<Self, TextureError> {
        if desc.width == 0 || desc.height == 0 || desc.pipe_bank_xor != 0 {
            return Err(TextureError::InvalidLayout);
        }

        let elem_bytes = desc.element.bytes();
        let linear_elems = desc
            .width
            .checked_mul(desc.height)
            .ok_or(TextureError::SizeOverflow)?;
        let linear_bytes = linear_elems
            .checked_mul(elem_bytes)
            .ok_or(TextureError::SizeOverflow)?;

        match desc.swizzle.log2_tile_bytes() {
            None => Ok(Self {
                desc,
                x_bits: 0,
                y_bits: 0,
                tile_width: 1,
                tile_height: 1,
                tiles_x: desc.width,
                tile_bytes: elem_bytes,
                tiled_bytes: linear_bytes,
                linear_bytes,
            }),
            Some(log2_tile_bytes) => {
                let elem_bits = log2_tile_bytes - desc.element.log2_bytes();
                let x_bits = elem_bits.div_ceil(2);
                let y_bits = elem_bits / 2;
                let tile_width = 1usize << x_bits;
                let tile_height = 1usize << y_bits;
                let tiles_x = desc.width.div_ceil(tile_width);
                let tiles_y = desc.height.div_ceil(tile_height);
                let total_tiles = tiles_x
                    .checked_mul(tiles_y)
                    .ok_or(TextureError::SizeOverflow)?;
                let tile_bytes = 1usize << log2_tile_bytes;
                let tiled_bytes = total_tiles
                    .checked_mul(tile_bytes)
                    .ok_or(TextureError::SizeOverflow)?;

                Ok(Self {
                    desc,
                    x_bits,
                    y_bits,
                    tile_width,
                    tile_height,
                    tiles_x,
                    tile_bytes,
                    tiled_bytes,
                    linear_bytes,
                })
            }
        }
    }

    /// Returns the tile dimensions `(width, height)` in elements, or `(1, 1)` for linear surfaces.
    pub const fn tile_extent_elements(&self) -> (usize, usize) {
        (self.tile_width, self.tile_height)
    }

    /// Returns the total byte size of the tiled backing buffer (including edge tile padding).
    pub const fn tiled_byte_len(&self) -> usize {
        self.tiled_bytes
    }

    /// Returns the exact byte size of the tightly packed row-major linear buffer.
    pub const fn linear_byte_len(&self) -> usize {
        self.linear_bytes
    }

    /// Returns the byte offset of element `(x, y)` inside the tiled surface.
    pub fn element_offset(&self, x: usize, y: usize) -> Result<usize, TextureError> {
        if x >= self.desc.width || y >= self.desc.height {
            return Err(TextureError::OutOfBounds);
        }

        let elem_bytes = self.desc.element.bytes();
        if self.desc.swizzle == SwizzleMode::Linear {
            return Ok((y * self.desc.width + x) * elem_bytes);
        }

        let tile_x = x >> self.x_bits;
        let tile_y = y >> self.y_bits;
        let local_x = x & (self.tile_width - 1);
        let local_y = y & (self.tile_height - 1);
        let in_tile_elem = match self.desc.swizzle {
            SwizzleMode::Micro256BS | SwizzleMode::Block4KBS | SwizzleMode::Block64KBS => {
                standard_tile_index(self.desc.swizzle, self.desc.element, local_x, local_y)
            }
            SwizzleMode::Block64KBZ => {
                morton_interleave(local_x, self.x_bits, local_y, self.y_bits, false)
            }
            SwizzleMode::Linear => unreachable!(),
        };

        let tile_index = tile_y * self.tiles_x + tile_x;
        Ok(tile_index * self.tile_bytes + in_tile_elem * elem_bytes)
    }

    /// Converts a tiled byte slice into a tightly packed row-major linear byte vector.
    pub fn detile_to_linear(&self, tiled: &[u8]) -> Result<Vec<u8>, TextureError> {
        if tiled.len() != self.tiled_bytes {
            return Err(TextureError::InvalidByteLength);
        }
        let mut linear = Vec::new();
        linear
            .try_reserve_exact(self.linear_bytes)
            .map_err(|_| TextureError::AllocationFailed)?;

        if self.desc.swizzle == SwizzleMode::Linear {
            linear.extend_from_slice(tiled);
            return Ok(linear);
        }

        // Runs are appended in linear order (tile row, local row, tile column,
        // run), so the reserved vector needs no zero-filled pre-pass.
        self.detile_run_slices(tiled, |run| linear.extend_from_slice(run));
        debug_assert_eq!(linear.len(), self.linear_bytes);
        Ok(linear)
    }

    /// Detiles `tiled` into the first [`Self::linear_byte_len`] bytes of `out`
    /// as a tightly packed row-major buffer, leaving any trailing bytes of
    /// `out` untouched. This lets an upload batch reuse one destination
    /// buffer across subresources instead of allocating per detile.
    pub fn detile_into(&self, tiled: &[u8], out: &mut [u8]) -> Result<(), TextureError> {
        if tiled.len() != self.tiled_bytes || out.len() < self.linear_bytes {
            return Err(TextureError::InvalidByteLength);
        }
        if self.desc.swizzle == SwizzleMode::Linear {
            out[..self.linear_bytes].copy_from_slice(tiled);
            return Ok(());
        }
        // Sequential run splits keep the destination cursor bounds-check free:
        // the runs exactly partition `out[..linear_bytes]` in linear order.
        let out = &mut out[..self.linear_bytes];
        // Dispatch once on the element size: each run then copies whole
        // elements of a statically known width instead of calling `memcpy`
        // for every few-byte run.
        match self.desc.element {
            ElementLayout::Bpp1 => self.detile_runs::<1>(tiled, out),
            ElementLayout::Bpp2 => self.detile_runs::<2>(tiled, out),
            ElementLayout::Bpp4 => self.detile_runs::<4>(tiled, out),
            ElementLayout::Bpp8 => self.detile_runs::<8>(tiled, out),
            ElementLayout::Bpp16 => self.detile_runs::<16>(tiled, out),
        }
        Ok(())
    }

    /// Copies each run into `out` as `ELEM`-byte elements.
    fn detile_runs<const ELEM: usize>(&self, tiled: &[u8], out: &mut [u8]) {
        let mut rest = out;
        self.detile_run_slices(tiled, |run| {
            debug_assert_eq!(run.len() % ELEM, 0);
            let (dst, tail) = std::mem::take(&mut rest).split_at_mut(run.len());
            for (dst, src) in dst
                .as_chunks_mut::<ELEM>()
                .0
                .iter_mut()
                .zip(run.as_chunks::<ELEM>().0)
            {
                *dst = *src;
            }
            rest = tail;
        });
        debug_assert!(rest.is_empty());
    }

    /// Packs a tightly packed row-major linear byte slice into the tiled layout (zeroing edge padding).
    pub fn tile_from_linear(&self, linear: &[u8]) -> Result<Vec<u8>, TextureError> {
        if linear.len() != self.linear_bytes {
            return Err(TextureError::InvalidByteLength);
        }
        let mut tiled = Vec::new();
        tiled
            .try_reserve_exact(self.tiled_bytes)
            .map_err(|_| TextureError::AllocationFailed)?;
        tiled.resize(self.tiled_bytes, 0);
        self.tile_runs_into(linear, &mut tiled);
        Ok(tiled)
    }

    /// Packs `linear` into the first [`Self::tiled_byte_len`] bytes of `out`,
    /// zeroing edge-tile padding and leaving any trailing bytes untouched.
    pub fn tile_into(&self, linear: &[u8], out: &mut [u8]) -> Result<(), TextureError> {
        if linear.len() != self.linear_bytes || out.len() < self.tiled_bytes {
            return Err(TextureError::InvalidByteLength);
        }
        let out = &mut out[..self.tiled_bytes];
        out.fill(0);
        self.tile_runs_into(linear, out);
        Ok(())
    }

    /// Copies whole maximal runs of elements that are contiguous in both the
    /// linear row and their tile, one slice per run instead of one offset
    /// computation and bounds check per element. Runs are precomputed once
    /// per call for a full tile row and reused for every tile, mirroring
    /// larp's per-macro-tile block copy (`crates/larp-formats/src/texture.rs`).
    fn tile_runs_into(&self, linear: &[u8], tiled: &mut [u8]) {
        if self.desc.swizzle == SwizzleMode::Linear {
            tiled.copy_from_slice(linear);
            return;
        }
        match self.desc.element {
            ElementLayout::Bpp1 => self.tile_runs_typed::<1>(linear, tiled),
            ElementLayout::Bpp2 => self.tile_runs_typed::<2>(linear, tiled),
            ElementLayout::Bpp4 => self.tile_runs_typed::<4>(linear, tiled),
            ElementLayout::Bpp8 => self.tile_runs_typed::<8>(linear, tiled),
            ElementLayout::Bpp16 => self.tile_runs_typed::<16>(linear, tiled),
        }
    }

    /// Packs each run into its tile as `ELEM`-byte elements.
    fn tile_runs_typed<const ELEM: usize>(&self, linear: &[u8], tiled: &mut [u8]) {
        let rows_runs = self.tile_row_runs();
        let mut rest = linear;
        for_each_tile_run(self, &rows_runs, ELEM, |dst_off, len_bytes| {
            debug_assert_eq!(len_bytes % ELEM, 0);
            let (src, tail) = rest.split_at(len_bytes);
            let dst = &mut tiled[dst_off..dst_off + len_bytes];
            for (dst, src) in dst
                .as_chunks_mut::<ELEM>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<ELEM>().0)
            {
                *dst = *src;
            }
            rest = tail;
        });
    }

    /// Emits each maximal both-contiguous run of `tiled` in linear order.
    fn detile_run_slices<F: FnMut(&[u8])>(&self, tiled: &[u8], mut emit: F) {
        let elem_bytes = self.desc.element.bytes();
        let rows_runs = self.tile_row_runs();
        for_each_tile_run(self, &rows_runs, elem_bytes, |src_off, len_bytes| {
            emit(&tiled[src_off..src_off + len_bytes])
        });
    }

    /// Maximal runs of consecutive in-tile element indices along each local
    /// tile row. The local x of a run is the cumulative length of the runs
    /// before it in its row. Only rows present in this surface are computed.
    fn tile_row_runs(&self) -> Vec<Vec<TileRun>> {
        let masks = match self.desc.swizzle {
            SwizzleMode::Block64KBZ | SwizzleMode::Linear => None,
            swizzle => Some(standard_masks(swizzle, self.desc.element)),
        };
        let elem_of = |lx: usize, ly: usize| -> u32 {
            match masks {
                Some((xb, yb)) => tile_index_from_masks(xb, yb, lx, ly) as u32,
                None => morton_interleave(lx, self.x_bits, ly, self.y_bits, false) as u32,
            }
        };
        let rows = self.tile_height.min(self.desc.height);
        let mut all = Vec::with_capacity(rows);
        for ly in 0..rows {
            let mut runs: Vec<TileRun> = Vec::new();
            for lx in 0..self.tile_width {
                let elem = elem_of(lx, ly);
                match runs.last_mut() {
                    // Consecutive local x continuing the run is contiguous in
                    // the tile (element indices increase by one), so the whole
                    // run is one memcpy in both directions.
                    Some(run) if run.elem + run.len == elem => run.len += 1,
                    _ => runs.push(TileRun { elem, len: 1 }),
                }
            }
            all.push(runs);
        }
        all
    }
}

/// Validates `desc`, detiles `tiled`, and returns a tightly packed row-major buffer.
pub fn detile_to_linear(tiled: &[u8], desc: TiledSurfaceDesc) -> Result<Vec<u8>, TextureError> {
    TiledSurfaceLayout::new(desc)?.detile_to_linear(tiled)
}

/// Validates `desc` and packs `linear` into the tiled representation.
pub fn tile_from_linear(linear: &[u8], desc: TiledSurfaceDesc) -> Result<Vec<u8>, TextureError> {
    TiledSurfaceLayout::new(desc)?.tile_from_linear(linear)
}

/// One maximal run of elements contiguous in both a linear row and their
/// tile: `len` elements starting at in-tile element `elem`.
struct TileRun {
    elem: u32,
    len: u32,
}

/// Walks every tile run of `layout` in linear (row-major) order: tile row,
/// local row, tile column, then run within the row segment. Edge tiles are
/// clipped to the surface extent. `visit` receives each run's byte offset in
/// the tiled buffer and its byte length. The runs partition the linear
/// buffer exactly, in order.
fn for_each_tile_run(
    layout: &TiledSurfaceLayout,
    rows_runs: &[Vec<TileRun>],
    elem_bytes: usize,
    mut visit: impl FnMut(usize, usize),
) {
    let tiles_y = layout.desc.height.div_ceil(layout.tile_height);
    for ty in 0..tiles_y {
        let tile_h = (layout.desc.height - ty * layout.tile_height).min(layout.tile_height);
        for row_runs in rows_runs.iter().take(tile_h) {
            for tx in 0..layout.tiles_x {
                let tile_w = (layout.desc.width - tx * layout.tile_width).min(layout.tile_width);
                let tile_base = (ty * layout.tiles_x + tx) * layout.tile_bytes;
                if tile_w == layout.tile_width {
                    // Whole tile: every precomputed run is used at full length,
                    // so the per-run column cursor and clipping branch drop out.
                    for run in row_runs {
                        visit(
                            tile_base + run.elem as usize * elem_bytes,
                            run.len as usize * elem_bytes,
                        );
                    }
                    continue;
                }
                let mut lx = 0usize;
                for run in row_runs {
                    if lx >= tile_w {
                        break;
                    }
                    let len = (run.len as usize).min(tile_w - lx);
                    visit(tile_base + run.elem as usize * elem_bytes, len * elem_bytes);
                    lx += len;
                }
            }
        }
    }
}

// Standard GFX10 tile permutations measured using public AMD AddrLib.
// Reference: Mesa aef7195d4f0eb45087c1d3c2baa596595efe6d96; FAMILY_NV, revision 0x28, GB_ADDR_CONFIG 0x444,
// pipe_bank_xor=0, single mip/slice/sample. Not an Xbox layout mapping.
fn standard_masks(
    swizzle: SwizzleMode,
    element: ElementLayout,
) -> (&'static [usize], &'static [usize]) {
    match (swizzle, element.bytes()) {
        (SwizzleMode::Micro256BS, 1) => (&[1, 2, 4, 8], &[16, 32, 64, 128]),
        (SwizzleMode::Micro256BS, 2) => (&[1, 2, 4, 64], &[8, 16, 32]),
        (SwizzleMode::Micro256BS, 4) => (&[1, 2, 32], &[4, 8, 16]),
        (SwizzleMode::Micro256BS, 8) => (&[1, 8, 16], &[2, 4]),
        (SwizzleMode::Micro256BS, 16) => (&[4, 8], &[1, 2]),
        (SwizzleMode::Block4KBS, 1) => (&[1, 2, 4, 8, 512, 2048], &[16, 32, 64, 128, 256, 1024]),
        (SwizzleMode::Block4KBS, 2) => (&[1, 2, 4, 64, 256, 1024], &[8, 16, 32, 128, 512]),
        (SwizzleMode::Block4KBS, 4) => (&[1, 2, 32, 128, 512], &[4, 8, 16, 64, 256]),
        (SwizzleMode::Block4KBS, 8) => (&[1, 8, 16, 64, 256], &[2, 4, 32, 128]),
        (SwizzleMode::Block4KBS, 16) => (&[4, 8, 32, 128], &[1, 2, 16, 64]),
        (SwizzleMode::Block64KBS, 1) => (
            &[1, 2, 4, 8, 512, 2048, 8192, 32768],
            &[16, 32, 64, 128, 256, 1024, 4096, 16384],
        ),
        (SwizzleMode::Block64KBS, 2) => (
            &[1, 2, 4, 64, 256, 1024, 4096, 16384],
            &[8, 16, 32, 128, 512, 2048, 8192],
        ),
        (SwizzleMode::Block64KBS, 4) => (
            &[1, 2, 32, 128, 512, 2048, 8192],
            &[4, 8, 16, 64, 256, 1024, 4096],
        ),
        (SwizzleMode::Block64KBS, 8) => (
            &[1, 8, 16, 64, 256, 1024, 4096],
            &[2, 4, 32, 128, 512, 2048],
        ),
        (SwizzleMode::Block64KBS, 16) => (&[4, 8, 32, 128, 512, 2048], &[1, 2, 16, 64, 256, 1024]),
        _ => unreachable!("standard tile mode and supported element size"),
    }
}

/// Branch-free deposit of x/y bits into a standard tile element index: each
/// mask bit is included exactly when the corresponding coordinate bit is set.
fn tile_index_from_masks(xb: &[usize], yb: &[usize], x: usize, y: usize) -> usize {
    let mut index = 0;
    for (i, &mask) in xb.iter().enumerate() {
        index |= mask * ((x >> i) & 1);
    }
    for (i, &mask) in yb.iter().enumerate() {
        index |= mask * ((y >> i) & 1);
    }
    index
}

fn standard_tile_index(swizzle: SwizzleMode, element: ElementLayout, x: usize, y: usize) -> usize {
    let (xb, yb) = standard_masks(swizzle, element);
    tile_index_from_masks(xb, yb, x, y)
}

fn morton_interleave(
    local_x: usize,
    x_bits: u32,
    local_y: usize,
    y_bits: u32,
    x_first: bool,
) -> usize {
    let mut index = 0usize;
    let mut out_bit = 0u32;
    let max_bits = x_bits.max(y_bits);
    for bit in 0..max_bits {
        if x_first {
            if bit < x_bits {
                index |= ((local_x >> bit) & 1) << out_bit;
                out_bit += 1;
            }
            if bit < y_bits {
                index |= ((local_y >> bit) & 1) << out_bit;
                out_bit += 1;
            }
        } else {
            if bit < y_bits {
                index |= ((local_y >> bit) & 1) << out_bit;
                out_bit += 1;
            }
            if bit < x_bits {
                index |= ((local_x >> bit) & 1) << out_bit;
                out_bit += 1;
            }
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bc1Upload, Bc1UploadDesc, BptcFormat, BptcUpload, BptcUploadDesc};

    #[test]
    fn micro_and_macro_tile_extents_match_rdna2_geometry() {
        let cases = [
            (SwizzleMode::Linear, ElementLayout::Bpp4, (1, 1)),
            (SwizzleMode::Micro256BS, ElementLayout::Bpp1, (16, 16)),
            (SwizzleMode::Micro256BS, ElementLayout::Bpp2, (16, 8)),
            (SwizzleMode::Micro256BS, ElementLayout::Bpp4, (8, 8)),
            (SwizzleMode::Micro256BS, ElementLayout::Bpp8, (8, 4)),
            (SwizzleMode::Micro256BS, ElementLayout::Bpp16, (4, 4)),
            (SwizzleMode::Block4KBS, ElementLayout::Bpp1, (64, 64)),
            (SwizzleMode::Block4KBS, ElementLayout::Bpp2, (64, 32)),
            (SwizzleMode::Block4KBS, ElementLayout::Bpp4, (32, 32)),
            (SwizzleMode::Block4KBS, ElementLayout::Bpp8, (32, 16)),
            (SwizzleMode::Block4KBS, ElementLayout::Bpp16, (16, 16)),
            (SwizzleMode::Block64KBS, ElementLayout::Bpp1, (256, 256)),
            (SwizzleMode::Block64KBS, ElementLayout::Bpp2, (256, 128)),
            (SwizzleMode::Block64KBS, ElementLayout::Bpp4, (128, 128)),
            (SwizzleMode::Block64KBS, ElementLayout::Bpp8, (128, 64)),
            (SwizzleMode::Block64KBS, ElementLayout::Bpp16, (64, 64)),
            (SwizzleMode::Block64KBZ, ElementLayout::Bpp4, (128, 128)),
        ];

        for (swizzle, element, expected) in cases {
            let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
                width: expected.0,
                height: expected.1,
                element,
                swizzle,
                pipe_bank_xor: 0,
            })
            .expect("tile geometry should be valid");
            assert_eq!(layout.tile_extent_elements(), expected);
            if let Some(tile_bytes) = swizzle.tile_bytes() {
                assert_eq!(layout.tiled_byte_len(), tile_bytes);
                assert_eq!(expected.0 * expected.1 * element.bytes(), tile_bytes);
            }
        }
    }

    #[test]
    fn roundtrip_and_bijectivity_across_modes_bpps_and_edge_dimensions() {
        let modes = [
            SwizzleMode::Linear,
            SwizzleMode::Micro256BS,
            SwizzleMode::Block4KBS,
            SwizzleMode::Block64KBS,
            SwizzleMode::Block64KBZ,
        ];
        let elements = [
            ElementLayout::Bpp1,
            ElementLayout::Bpp2,
            ElementLayout::Bpp4,
            ElementLayout::Bpp8,
            ElementLayout::Bpp16,
        ];
        let dims = [(1, 1), (5, 3), (17, 13), (65, 33)];

        for &swizzle in &modes {
            for &element in &elements {
                for &(width, height) in &dims {
                    let desc = TiledSurfaceDesc {
                        width,
                        height,
                        element,
                        swizzle,
                        pipe_bank_xor: 0,
                    };
                    let layout = TiledSurfaceLayout::new(desc).expect("valid surface");
                    let linear_len = layout.linear_byte_len();
                    let elem_bytes = element.bytes();
                    let mut linear = Vec::with_capacity(linear_len);
                    for i in 0..width * height {
                        for b in 0..elem_bytes {
                            linear.push(((i * 31 + b * 7 + 3) & 0xff) as u8);
                        }
                    }

                    // Every element offset must be distinct and stay within bounds.
                    let mut seen_offsets = std::collections::BTreeSet::new();
                    for y in 0..height {
                        for x in 0..width {
                            let off = layout.element_offset(x, y).expect("in-bounds element");
                            assert_eq!(off % elem_bytes, 0);
                            assert!(off + elem_bytes <= layout.tiled_byte_len());
                            assert!(seen_offsets.insert(off), "duplicate offset {off}");
                        }
                    }

                    let tiled = layout.tile_from_linear(&linear).expect("tile");
                    let roundtrip = layout.detile_to_linear(&tiled).expect("detile");
                    assert_eq!(roundtrip, linear);
                }
            }
        }
    }

    #[test]
    fn into_buffer_variants_match_allocating_ones_and_spare_the_tail() {
        for swizzle in [
            SwizzleMode::Micro256BS,
            SwizzleMode::Block4KBS,
            SwizzleMode::Block64KBS,
            SwizzleMode::Block64KBZ,
        ] {
            // Every element width has its own typed run-copy instantiation.
            for element in [
                ElementLayout::Bpp1,
                ElementLayout::Bpp2,
                ElementLayout::Bpp4,
                ElementLayout::Bpp8,
                ElementLayout::Bpp16,
            ] {
                let desc = TiledSurfaceDesc {
                    width: 17,
                    height: 13,
                    element,
                    swizzle,
                    pipe_bank_xor: 0,
                };
                let layout = TiledSurfaceLayout::new(desc).expect("valid surface");
                let linear_len = layout.linear_byte_len();
                let linear: Vec<u8> = (0..linear_len).map(|i| (i * 31 + 7) as u8).collect();
                let tiled = layout.tile_from_linear(&linear).expect("tile");

                // detile_into over a reused buffer with a sentinel tail.
                let mut buf = vec![0xAAu8; linear_len + 11];
                layout.detile_into(&tiled, &mut buf).expect("detile into");
                assert_eq!(&buf[..linear_len], linear.as_slice());
                assert_eq!(&buf[linear_len..], [0xAA; 11]);
                // And it agrees with the allocating detile byte for byte.
                assert_eq!(layout.detile_to_linear(&tiled).expect("detile"), linear);

                // tile_into over a dirty buffer: padding must come out zeroed.
                let mut tbuf = vec![0x55u8; layout.tiled_byte_len() + 5];
                layout.tile_into(&linear, &mut tbuf).expect("tile into");
                assert_eq!(&tbuf[..layout.tiled_byte_len()], tiled.as_slice());
                assert_eq!(&tbuf[layout.tiled_byte_len()..], [0x55; 5]);

                assert_eq!(
                    layout.detile_into(&tiled, &mut buf[..linear_len - 1]),
                    Err(TextureError::InvalidByteLength)
                );
                assert_eq!(
                    layout.tile_into(&linear[..linear_len - 8], &mut tbuf),
                    Err(TextureError::InvalidByteLength)
                );
            }
        }
    }

    #[test]
    fn s_and_z_modes_produce_distinct_intra_tile_order_at_64kb() {
        let s_layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: 128,
            height: 128,
            element: ElementLayout::Bpp4,
            swizzle: SwizzleMode::Block64KBS,
            pipe_bank_xor: 0,
        })
        .expect("64KB S layout");
        let z_layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: 128,
            height: 128,
            element: ElementLayout::Bpp4,
            swizzle: SwizzleMode::Block64KBZ,
            pipe_bank_xor: 0,
        })
        .expect("64KB Z layout");

        // Standard offsets are measured; the existing software-modeled Z layout remains separate.
        assert_eq!(s_layout.element_offset(1, 0), Ok(4));
        assert_eq!(s_layout.element_offset(0, 1), Ok(16));
        assert_eq!(z_layout.element_offset(0, 1), Ok(4));
        assert_eq!(z_layout.element_offset(1, 0), Ok(8));
    }

    #[test]
    fn rejects_invalid_layouts_overflows_bounds_and_nonzero_xor() {
        assert_eq!(
            TiledSurfaceLayout::new(TiledSurfaceDesc {
                width: 0,
                height: 4,
                element: ElementLayout::Bpp4,
                swizzle: SwizzleMode::Micro256BS,
                pipe_bank_xor: 0,
            }),
            Err(TextureError::InvalidLayout)
        );
        assert_eq!(
            TiledSurfaceLayout::new(TiledSurfaceDesc {
                width: 8,
                height: 8,
                element: ElementLayout::Bpp4,
                swizzle: SwizzleMode::Block64KBS,
                pipe_bank_xor: 1,
            }),
            Err(TextureError::InvalidLayout)
        );
        assert_eq!(
            ElementLayout::from_bytes(3),
            Err(TextureError::InvalidLayout)
        );
        assert_eq!(
            TiledSurfaceLayout::new(TiledSurfaceDesc {
                width: usize::MAX,
                height: 2,
                element: ElementLayout::Bpp4,
                swizzle: SwizzleMode::Block4KBS,
                pipe_bank_xor: 0,
            }),
            Err(TextureError::SizeOverflow)
        );

        let desc = TiledSurfaceDesc {
            width: 5,
            height: 3,
            element: ElementLayout::Bpp4,
            swizzle: SwizzleMode::Micro256BS,
            pipe_bank_xor: 0,
        };
        let layout = TiledSurfaceLayout::new(desc).expect("valid");
        assert_eq!(layout.element_offset(5, 0), Err(TextureError::OutOfBounds));
        assert_eq!(layout.element_offset(0, 3), Err(TextureError::OutOfBounds));
        assert_eq!(
            detile_to_linear(&[0u8; 255], desc),
            Err(TextureError::InvalidByteLength)
        );
        assert_eq!(
            tile_from_linear(&[0u8; 4], desc),
            Err(TextureError::InvalidByteLength)
        );
    }

    #[test]
    fn compressed_bc1_and_bc7_detiling_integrates_with_upload_wrappers() {
        // 5x3 texels => 2x1 4x4 blocks.
        let bc1_desc = TiledSurfaceDesc {
            width: 2,
            height: 1,
            element: ElementLayout::from_bc_format(BcFormat::Bc1).expect("BC1 element size"),
            swizzle: SwizzleMode::Micro256BS,
            pipe_bank_xor: 0,
        };
        let bc1_blocks = [
            0x00, 0xf8, 0xe0, 0x07, 0x00, 0x00, 0x00, 0x00, //
            0x1f, 0x00, 0xff, 0xff, 0x55, 0x55, 0x55, 0x55,
        ];
        let tiled_bc1 = tile_from_linear(&bc1_blocks, bc1_desc).expect("tile BC1");
        assert_eq!(tiled_bc1.len(), 256);
        let linear_bc1 = detile_to_linear(&tiled_bc1, bc1_desc).expect("detile BC1");
        let upload_bc1 = Bc1Upload::new(
            &linear_bc1,
            Bc1UploadDesc {
                width: 5,
                height: 3,
                mips: 1,
                layers: 1,
                format: 1,
                usage: 1,
                row_pitch: 16,
                slice_pitch: 16,
            },
        )
        .expect("Bc1Upload validates detiled blocks");
        assert_eq!(
            upload_bc1.subresource(0, 0).expect("subresource").bytes,
            &bc1_blocks
        );

        let bc7_desc = TiledSurfaceDesc {
            width: 2,
            height: 2,
            element: ElementLayout::from_bc_format(BcFormat::Bc7).expect("BC7 element size"),
            swizzle: SwizzleMode::Block4KBS,
            pipe_bank_xor: 0,
        };
        let bc7_blocks: Vec<u8> = (0..64u8).collect();
        let tiled_bc7 = tile_from_linear(&bc7_blocks, bc7_desc).expect("tile BC7");
        assert_eq!(tiled_bc7.len(), 4096);
        let linear_bc7 = detile_to_linear(&tiled_bc7, bc7_desc).expect("detile BC7");
        let upload_bc7 = BptcUpload::new(
            &linear_bc7,
            BptcUploadDesc {
                width: 5,
                height: 5,
                mips: 1,
                layers: 1,
                format: BptcFormat::Bc7Unorm,
                row_pitch: 32,
                slice_pitch: 64,
            },
        )
        .expect("BptcUpload validates detiled BC7 blocks");
        assert_eq!(
            upload_bc7.subresource(0, 0).expect("subresource").bytes,
            &bc7_blocks
        );
    }

    #[test]
    fn runtime_layout_dds_marker_and_usage_flags_stay_distinct() {
        assert_eq!(
            RuntimeTextureLayout::from_raw(0),
            RuntimeTextureLayout::Unknown
        );
        assert_eq!(
            RuntimeTextureLayout::from_raw(1),
            RuntimeTextureLayout::RowMajor
        );
        assert!(RuntimeTextureLayout::RowMajor.is_explicit_linear());
        assert!(RuntimeTextureLayout::from_raw(0x100).is_explicit_linear());
        assert!(!RuntimeTextureLayout::Unknown.is_explicit_linear());
        assert!(!RuntimeTextureLayout::from_raw(0x105).is_explicit_linear());
        assert_ne!(
            u32::from_le_bytes(DdsPlatformMarker::Scarlett.fourcc()),
            RuntimeTextureLayout::RUNTIME_SWIZZLE_PREFIX
        );
        assert_ne!(
            TextureUsageFlags::SHADER_RESOURCE.0,
            RuntimeTextureLayout::RUNTIME_SWIZZLE_PREFIX
        );
    }
}
