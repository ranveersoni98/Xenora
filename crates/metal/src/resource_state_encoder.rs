// SPDX-License-Identifier: GPL-3.0-or-later

//! Sparse texture page state for `MTLResourceStateCommandEncoder`.
//!
//! `MTLResourceStateCommandEncoder` is the encoder that changes how a sparse
//! texture's tiles are backed: it maps and unmaps tile regions
//! (`updateTextureMapping:region:mipLevel:slice:mode:`), moves mappings between
//! two sparse textures from one heap, and orders that work with `MTLFence`
//! updates and waits. This module models that state on the CPU so an encoded
//! operation sequence can be replayed and validated in tests. It creates no
//! Metal object and needs no GPU.
//!
//! Primary sources for the modeled contract:
//! - SDK header `MTLResourceStateCommandEncoder.h` in the macOS SDK
//!   (`xcrun --show-sdk-path`): `MTLSparseTextureMappingMode` (lines 19-27),
//!   `updateTextureMappings:...` (55-63), `updateTextureMapping:region:...`
//!   (66-73), the indirect form (76-87), `updateFence:` (90-95),
//!   `waitForFence:` (98-103) and `moveTextureMappingsFromTexture:...`
//!   (107-120). Every method of the protocol is `@optional` (line 53).
//! - `MTLTexture.h` 465-475: `firstMipmapInTail` and `tailSizeInBytes`;
//!   mapping a tail mip maps all subsequent mips.
//! - `MTLDevice.h` 1098-1135: `sparseTileSizeWithTextureType:...`,
//!   `sparseTileSizeInBytes` and the pixel/tile region conversion helpers.
//! - `MTLCommandBuffer.h` 424-425: the encoder comes from a command buffer
//!   (`resourceStateCommandEncoder`), macOS 11+.
//! - Apple documentation:
//!   <https://developer.apple.com/documentation/metal/mtlresourcestatecommandencoder>
//!
//! ## Verdict
//!
//! The CPU-testable part is implemented here: a per-texture sparse tile model
//! (mapped/unmapped tiles, per-slice tail unit, pixel-region validation
//! against mip and texture dimensions), and an encoder operation log that
//! replays mapping, fence and mapping-move operations against a texture set
//! and validates them. The live encoder path is **not** implemented:
//! - `crates/metal/src/resources.rs:251-258` refuses `HeapKind::Sparse`, so no
//!   sparse heap can be created today.
//! - `crates/metal/Cargo.toml:59-91` enables no `MTLResourceStateCommandEncoder`,
//!   `MTLResourceStatePass` or `MTLFence` objc2-metal features.
//! - No code allocates a sparse texture, queries its tile size or obtains a
//!   resource-state encoder.
//!
//! Plan for the native path, in order:
//! 1. `crates/metal/Cargo.toml`: add the `MTLResourceStateCommandEncoder`,
//!    `MTLResourceStatePass` and `MTLFence` objc2-metal features.
//! 2. `crates/metal/src/resources.rs:251-258`: accept `HeapKind::Sparse`,
//!    create the heap with `MTLHeapDescriptor.sparsePageSize`
//!    (`MTLHeap.h:70-73`) and, for placement sparse textures,
//!    `maxCompatiblePlacementSparsePageSize` (`MTLHeap.h:103-112`).
//! 3. Query `sparseTileSizeWithTextureType:pixelFormat:sampleCount:` and
//!    `sparseTileSizeInBytes` (`MTLDevice.h:1098-1109`), plus
//!    `firstMipmapInTail`/`tailSizeInBytes` (`MTLTexture.h:465-475`), and fill
//!    a [`SparseTextureDesc`] from them.
//! 4. Obtain `resourceStateCommandEncoder` (`MTLCommandBuffer.h:424`), encode
//!    each [`ResourceStateOp`] of a [`ResourceStateLog`], then fences
//!    (`MTLResourceStateCommandEncoder.h:90-103`), and in a `gpu-tests`
//!    integration test compare the device's observed mappings with this
//!    module's replay of the same log.
//!
//! Evidence scope: this is a specification-derived CPU model of Apple's
//! documented encoder contract. It is not a hardware verification, and it
//! says nothing about Xbox hardware, which Xenora cannot run on.

use std::collections::{BTreeMap, BTreeSet};

use crate::MetalError;

/// Upper bound on the sparse tiles one texture may track. A guard on this
/// model's own allocations, not a hardware limit.
pub const MAX_SPARSE_TILES: usize = 1 << 20;
/// Upper bound on texture array layers tracked by one layout. A guard, not a
/// hardware limit.
pub const MAX_SPARSE_TEXTURE_LAYERS: usize = 2048;
/// Upper bound on one texture dimension in this model, in pixels. A guard,
/// not a hardware limit.
pub const MAX_SPARSE_TEXTURE_DIMENSION: usize = 1 << 16;
/// Upper bound on the operations of one [`ResourceStateLog`].
pub const MAX_ENCODER_OPERATIONS: usize = 4096;

/// Mapping direction, mirroring `MTLSparseTextureMappingMode`
/// (`MTLResourceStateCommandEncoder.h:19-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseMappingMode {
    /// `MTLSparseTextureMappingModeMap`.
    Map,
    /// `MTLSparseTextureMappingModeUnmap`.
    Unmap,
}

impl SparseMappingMode {
    /// Stable lowercase label for log lines.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Unmap => "unmap",
        }
    }
}

/// Sparse tile extent in pixels, the `MTLSize` returned by
/// `sparseTileSizeWithTextureType:pixelFormat:sampleCount:`
/// (`MTLDevice.h:1098-1103`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileExtent {
    pub width: usize,
    pub height: usize,
    pub depth: usize,
}

/// A pixel region, the `MTLRegion` accepted by
/// `updateTextureMapping:region:mipLevel:slice:mode:`
/// (`MTLResourceStateCommandEncoder.h:66-73`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRegion {
    pub origin: [usize; 3],
    pub size: [usize; 3],
}

impl PixelRegion {
    #[must_use]
    pub const fn new(origin: [usize; 3], size: [usize; 3]) -> Self {
        Self { origin, size }
    }
}

/// Texture properties that must match for `moveTextureMappingsFromTexture:`
/// (`MTLResourceStateCommandEncoder.h:107-120`: texture format, texture type,
/// sample count, usage and resource options). Raw Metal enum values are kept
/// opaque here because the model only compares them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureCompatibility {
    pub pixel_format: u32,
    pub texture_type: u32,
    pub sample_count: usize,
    pub usage: u32,
    pub resource_options: u32,
}

/// Everything the model needs to know about one sparse texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseTextureDesc {
    pub width: usize,
    pub height: usize,
    pub depth: usize,
    pub mips: u32,
    pub array_layers: usize,
    /// Sparse tile extent for this texture's type, format and sample count.
    pub tile: TileExtent,
    /// Bytes per mapped tile (`MTLDevice.sparseTileSizeInBytes`,
    /// `MTLDevice.h` 1106-1109). Used only for footprint accounting.
    pub tile_bytes: u64,
    /// `MTLTexture.firstMipmapInTail` (`MTLTexture.h:465-469`). Levels at or
    /// after this index are packed in the tail and map as one unit per slice.
    pub first_mipmap_in_tail: Option<u32>,
    /// Identity of the sparse heap backing the texture. Mappings can move
    /// only between textures from the same heap.
    pub heap: u64,
    pub compatibility: TextureCompatibility,
}

/// One mip level's tile grid inside a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LevelGrid {
    /// Offset of this level's first tile within one slice.
    tile_offset: usize,
    tiles_x: usize,
    tiles_y: usize,
    tiles_z: usize,
    /// A tail level has no per-tile grid: it is one packed unit per slice.
    tail: bool,
}

impl LevelGrid {
    const TAIL: Self = Self {
        tile_offset: 0,
        tiles_x: 0,
        tiles_y: 0,
        tiles_z: 0,
        tail: true,
    };
}

/// Validated tile geometry of one sparse texture: mip extents, per-level tile
/// grids, and the packed tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseTextureLayout {
    desc: SparseTextureDesc,
    levels: Vec<LevelGrid>,
    tiles_per_slice: usize,
}

impl SparseTextureLayout {
    /// Validate `desc` and build its tile grid.
    pub fn new(desc: SparseTextureDesc) -> Result<Self, MetalError> {
        if desc.width == 0 || desc.height == 0 || desc.depth == 0 {
            return Err(MetalError::new(
                "sparse texture descriptor",
                "every texture dimension must be nonzero",
            ));
        }
        if desc.width > MAX_SPARSE_TEXTURE_DIMENSION
            || desc.height > MAX_SPARSE_TEXTURE_DIMENSION
            || desc.depth > MAX_SPARSE_TEXTURE_DIMENSION
        {
            return Err(MetalError::new(
                "sparse texture descriptor",
                format!("texture dimensions must not exceed {MAX_SPARSE_TEXTURE_DIMENSION}"),
            ));
        }
        if desc.mips == 0 || desc.mips > max_mip_count(desc.width, desc.height, desc.depth) {
            return Err(MetalError::new(
                "sparse texture descriptor",
                format!(
                    "mip count {} is outside 1..={}",
                    desc.mips,
                    max_mip_count(desc.width, desc.height, desc.depth)
                ),
            ));
        }
        if desc.array_layers == 0 || desc.array_layers > MAX_SPARSE_TEXTURE_LAYERS {
            return Err(MetalError::new(
                "sparse texture descriptor",
                format!("array layers must be between 1 and {MAX_SPARSE_TEXTURE_LAYERS}"),
            ));
        }
        if desc.tile.width == 0 || desc.tile.height == 0 || desc.tile.depth == 0 {
            return Err(MetalError::new(
                "sparse texture descriptor",
                "every sparse tile dimension must be nonzero",
            ));
        }
        if desc
            .first_mipmap_in_tail
            .is_some_and(|first| first >= desc.mips)
        {
            return Err(MetalError::new(
                "sparse texture descriptor",
                "first mipmap in tail must be below the mip count",
            ));
        }

        let mut levels = Vec::with_capacity(desc.mips as usize);
        let mut tiles_per_slice = 0usize;
        for level in 0..desc.mips {
            if desc
                .first_mipmap_in_tail
                .is_some_and(|first| level >= first)
            {
                levels.push(LevelGrid::TAIL);
                continue;
            }
            let [width, height, depth] = mip_extent_of(&desc, level);
            let tiles_x = width.div_ceil(desc.tile.width);
            let tiles_y = height.div_ceil(desc.tile.height);
            let tiles_z = depth.div_ceil(desc.tile.depth);
            let count = tiles_x
                .checked_mul(tiles_y)
                .and_then(|xy| xy.checked_mul(tiles_z))
                .ok_or_else(|| {
                    MetalError::new("sparse texture descriptor", "tile count overflow")
                })?;
            levels.push(LevelGrid {
                tile_offset: tiles_per_slice,
                tiles_x,
                tiles_y,
                tiles_z,
                tail: false,
            });
            tiles_per_slice = tiles_per_slice.checked_add(count).ok_or_else(|| {
                MetalError::new("sparse texture descriptor", "tile count overflow")
            })?;
        }

        let total = tiles_per_slice
            .checked_mul(desc.array_layers)
            .ok_or_else(|| MetalError::new("sparse texture descriptor", "tile count overflow"))?;
        if total > MAX_SPARSE_TILES {
            return Err(MetalError::new(
                "sparse texture descriptor",
                format!("{total} tiles exceed the {MAX_SPARSE_TILES} tile bound"),
            ));
        }

        Ok(Self {
            desc,
            levels,
            tiles_per_slice,
        })
    }

    #[must_use]
    pub const fn desc(&self) -> SparseTextureDesc {
        self.desc
    }

    /// Pixel extent of `level`, as `[width, height, depth]`.
    pub fn mip_extent(&self, level: u32) -> Result<[usize; 3], MetalError> {
        if level >= self.desc.mips {
            return Err(MetalError::new(
                "sparse texture region",
                format!("mip level {level} is outside {} levels", self.desc.mips),
            ));
        }
        Ok(mip_extent_of(&self.desc, level))
    }

    /// Tile grid of `level` as `[x, y, z]`, or `None` when the level is in the
    /// packed tail.
    pub fn level_tile_counts(&self, level: u32) -> Result<Option<[usize; 3]>, MetalError> {
        let grid = self.levels.get(level as usize).ok_or_else(|| {
            MetalError::new(
                "sparse texture region",
                format!("mip level {level} is outside {} levels", self.desc.mips),
            )
        })?;
        Ok((!grid.tail).then_some([grid.tiles_x, grid.tiles_y, grid.tiles_z]))
    }

    /// Number of tracked tiles in one array slice (tail levels contribute no
    /// tiles; the tail is one unit per slice).
    #[must_use]
    pub const fn tiles_per_slice(&self) -> usize {
        self.tiles_per_slice
    }

    /// Number of tracked tiles across every slice.
    #[must_use]
    pub const fn total_tiles(&self) -> usize {
        self.tiles_per_slice * self.desc.array_layers
    }

    /// Whether this texture has a packed tail.
    #[must_use]
    pub const fn has_tail(&self) -> bool {
        self.desc.first_mipmap_in_tail.is_some()
    }

    /// Validate a pixel region for `slice`/`level` and resolve it to tile
    /// coordinates. A region must lie inside the mip extent, start on a tile
    /// boundary, and either be a whole number of tiles or end exactly at the
    /// mip extent (the last tile may be partial). This is the model's
    /// contract, derived from the tile geometry; the encoder itself takes
    /// tile-aligned regions produced by `convertSparsePixelRegions:`
    /// (`MTLDevice.h` 1113-1135).
    fn region_target(
        &self,
        slice: usize,
        level: u32,
        region: PixelRegion,
    ) -> Result<RegionTarget, MetalError> {
        if slice >= self.desc.array_layers {
            return Err(MetalError::new(
                "sparse texture region",
                format!(
                    "slice {slice} is outside {} array layers",
                    self.desc.array_layers
                ),
            ));
        }
        let grid = *self.levels.get(level as usize).ok_or_else(|| {
            MetalError::new(
                "sparse texture region",
                format!("mip level {level} is outside {} levels", self.desc.mips),
            )
        })?;
        let extent = mip_extent_of(&self.desc, level);
        let tile = [
            self.desc.tile.width,
            self.desc.tile.height,
            self.desc.tile.depth,
        ];
        check_region_axis("x", region.origin[0], region.size[0], extent[0], tile[0])?;
        check_region_axis("y", region.origin[1], region.size[1], extent[1], tile[1])?;
        check_region_axis("z", region.origin[2], region.size[2], extent[2], tile[2])?;
        if grid.tail {
            return Ok(RegionTarget {
                slice,
                level,
                origin_tiles: [0; 3],
                tiles: [0; 3],
                tail: true,
            });
        }
        Ok(RegionTarget {
            slice,
            level,
            origin_tiles: [
                region.origin[0] / tile[0],
                region.origin[1] / tile[1],
                region.origin[2] / tile[2],
            ],
            tiles: [
                region.size[0].div_ceil(tile[0]),
                region.size[1].div_ceil(tile[1]),
                region.size[2].div_ceil(tile[2]),
            ],
            tail: false,
        })
    }
}

/// A region resolved to tile coordinates. `slice` and `level` are validated;
/// `origin_tiles` and `tiles` are meaningless for the tail unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegionTarget {
    slice: usize,
    level: u32,
    origin_tiles: [usize; 3],
    tiles: [usize; 3],
    tail: bool,
}

fn max_mip_count(width: usize, height: usize, depth: usize) -> u32 {
    let max_dimension = width.max(height).max(depth) as u64;
    // For a nonzero dimension: floor(log2(n)) + 1 == 64 - leading_zeros(n).
    u32::try_from(64 - u64::from(max_dimension.leading_zeros())).unwrap_or(u32::MAX)
}

fn mip_extent_of(desc: &SparseTextureDesc, level: u32) -> [usize; 3] {
    [
        (desc.width >> level).max(1),
        (desc.height >> level).max(1),
        (desc.depth >> level).max(1),
    ]
}

fn check_region_axis(
    axis: &str,
    origin: usize,
    size: usize,
    extent: usize,
    tile: usize,
) -> Result<(), MetalError> {
    if size == 0 {
        return Err(MetalError::new(
            "sparse texture region",
            format!("{axis} extent of the region must be nonzero"),
        ));
    }
    let end = origin.checked_add(size).ok_or_else(|| {
        MetalError::new(
            "sparse texture region",
            format!("{axis} origin {origin} plus size {size} overflows"),
        )
    })?;
    if end > extent {
        return Err(MetalError::new(
            "sparse texture region",
            format!("{axis} range {origin}..{end} exceeds the mip extent {extent}"),
        ));
    }
    if !origin.is_multiple_of(tile) {
        return Err(MetalError::new(
            "sparse texture region",
            format!("{axis} origin {origin} is not aligned to the {tile}-pixel tile"),
        ));
    }
    if !size.is_multiple_of(tile) && end != extent {
        return Err(MetalError::new(
            "sparse texture region",
            format!(
                "{axis} size {size} is not a whole number of {tile}-pixel tiles and does not reach the mip extent {extent}"
            ),
        ));
    }
    Ok(())
}

/// Live mapping state of one sparse texture: one flag per tracked tile plus
/// one flag per array slice for the packed tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseTextureState {
    layout: SparseTextureLayout,
    mapped: Vec<bool>,
    tail_mapped: Vec<bool>,
}

impl SparseTextureState {
    /// Allocate an unmapped texture state for `desc`.
    pub fn new(desc: SparseTextureDesc) -> Result<Self, MetalError> {
        let layout = SparseTextureLayout::new(desc)?;
        let tail_mapped = if layout.has_tail() {
            vec![false; desc.array_layers]
        } else {
            Vec::new()
        };
        Ok(Self {
            mapped: vec![false; layout.total_tiles()],
            tail_mapped,
            layout,
        })
    }

    #[must_use]
    pub const fn layout(&self) -> &SparseTextureLayout {
        &self.layout
    }

    /// Whether one tile (or, for a tail level, the slice's tail unit) is
    /// mapped.
    pub fn tile_mapped(
        &self,
        slice: usize,
        level: u32,
        tile: [usize; 3],
    ) -> Result<bool, MetalError> {
        if slice >= self.layout.desc.array_layers {
            return Err(MetalError::new(
                "sparse texture region",
                format!(
                    "slice {slice} is outside {} array layers",
                    self.layout.desc.array_layers
                ),
            ));
        }
        let grid = *self.layout.levels.get(level as usize).ok_or_else(|| {
            MetalError::new(
                "sparse texture region",
                format!(
                    "mip level {level} is outside {} levels",
                    self.layout.desc.mips
                ),
            )
        })?;
        if grid.tail {
            return Ok(self.tail_mapped[slice]);
        }
        if tile[0] >= grid.tiles_x || tile[1] >= grid.tiles_y || tile[2] >= grid.tiles_z {
            return Err(MetalError::new(
                "sparse texture region",
                format!(
                    "tile {tile:?} is outside the {}x{}x{} grid of mip {level}",
                    grid.tiles_x, grid.tiles_y, grid.tiles_z
                ),
            ));
        }
        let index = slice * self.layout.tiles_per_slice
            + grid.tile_offset
            + (tile[2] * grid.tiles_y + tile[1]) * grid.tiles_x
            + tile[0];
        Ok(self.mapped[index])
    }

    /// Number of mapped non-tail tiles across every slice.
    #[must_use]
    pub fn mapped_tile_count(&self) -> usize {
        self.mapped.iter().filter(|&&mapped| mapped).count()
    }

    /// Number of mapped tail units, one per array slice with a mapped tail.
    #[must_use]
    pub fn mapped_tail_units(&self) -> usize {
        self.tail_mapped.iter().filter(|&&mapped| mapped).count()
    }

    /// Mapped footprint in bytes for non-tail tiles. Tail bytes are the
    /// driver's `tailSizeInBytes` (`MTLTexture.h:472-475`) and are not modeled.
    #[must_use]
    pub fn mapped_bytes(&self) -> u64 {
        u64::try_from(self.mapped_tile_count())
            .unwrap_or(u64::MAX)
            .saturating_mul(self.layout.desc.tile_bytes)
    }

    /// Apply one `updateTextureMapping:` operation and return how many tiles
    /// changed state. Re-mapping an already mapped tile changes nothing.
    pub fn apply_mapping(
        &mut self,
        mode: SparseMappingMode,
        slice: usize,
        level: u32,
        region: PixelRegion,
    ) -> Result<usize, MetalError> {
        let target = self.layout.region_target(slice, level, region)?;
        let mapped = mode == SparseMappingMode::Map;
        if target.tail {
            let changed = usize::from(self.tail_mapped[target.slice] != mapped);
            self.tail_mapped[target.slice] = mapped;
            return Ok(changed);
        }
        let grid = self.layout.levels[target.level as usize];
        let base = target.slice * self.layout.tiles_per_slice + grid.tile_offset;
        let mut changed = 0;
        for z in target.origin_tiles[2]..target.origin_tiles[2] + target.tiles[2] {
            for y in target.origin_tiles[1]..target.origin_tiles[1] + target.tiles[1] {
                for x in target.origin_tiles[0]..target.origin_tiles[0] + target.tiles[0] {
                    let index = base + (z * grid.tiles_y + y) * grid.tiles_x + x;
                    if self.mapped[index] != mapped {
                        self.mapped[index] = mapped;
                        changed += 1;
                    }
                }
            }
        }
        Ok(changed)
    }
}

/// One operation encoded on a resource state encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceStateOp {
    /// `updateTextureMapping:region:mipLevel:slice:mode:`
    /// (`MTLResourceStateCommandEncoder.h:66-73`).
    UpdateMapping {
        texture: u64,
        mode: SparseMappingMode,
        slice: usize,
        level: u32,
        region: PixelRegion,
    },
    /// `updateFence:` (`MTLResourceStateCommandEncoder.h:90-95`).
    UpdateFence { fence: u64 },
    /// `waitForFence:` (`MTLResourceStateCommandEncoder.h:98-103`).
    WaitForFence { fence: u64 },
    /// `moveTextureMappingsFromTexture:...` (`MTLResourceStateCommandEncoder.h:107-120`).
    MoveMappings {
        source: u64,
        source_slice: usize,
        source_level: u32,
        source_origin: [usize; 3],
        source_size: [usize; 3],
        destination: u64,
        destination_slice: usize,
        destination_level: u32,
        destination_origin: [usize; 3],
    },
}

/// Ordered operations recorded for one resource state encoder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceStateLog {
    ops: Vec<ResourceStateOp>,
}

impl ResourceStateLog {
    #[must_use]
    pub const fn new() -> Self {
        Self { ops: Vec::new() }
    }

    /// Append one operation, bounded by [`MAX_ENCODER_OPERATIONS`].
    pub fn push(&mut self, op: ResourceStateOp) -> Result<(), MetalError> {
        if self.ops.len() >= MAX_ENCODER_OPERATIONS {
            return Err(MetalError::new(
                "resource state log",
                format!("at most {MAX_ENCODER_OPERATIONS} operations fit in one log"),
            ));
        }
        self.ops.push(op);
        Ok(())
    }

    #[must_use]
    pub fn ops(&self) -> &[ResourceStateOp] {
        &self.ops
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Replay the log against a copy of `textures` and validate every
    /// operation. Returns the final texture states and counters.
    pub fn replay(&self, textures: &SparseTextureSet) -> Result<ReplayOutcome, MetalError> {
        let mut textures = textures.clone();
        let mut updated_fences = BTreeSet::new();
        let mut outcome = ReplayOutcome {
            textures: SparseTextureSet::default(),
            mapping_operations: 0,
            tiles_mapped: 0,
            tiles_unmapped: 0,
            tiles_moved: 0,
            fence_updates: Vec::new(),
            fence_waits: Vec::new(),
        };

        for (index, op) in self.ops.iter().copied().enumerate() {
            match op {
                ResourceStateOp::UpdateMapping {
                    texture,
                    mode,
                    slice,
                    level,
                    region,
                } => {
                    let state = textures.textures.get_mut(&texture).ok_or_else(|| {
                        log_error(
                            index,
                            "sparse texture set",
                            format!("unknown texture {texture}"),
                        )
                    })?;
                    let changed = state
                        .apply_mapping(mode, slice, level, region)
                        .map_err(|error| log_error(index, error.operation, error.detail))?;
                    match mode {
                        SparseMappingMode::Map => outcome.tiles_mapped += changed,
                        SparseMappingMode::Unmap => outcome.tiles_unmapped += changed,
                    }
                    outcome.mapping_operations += 1;
                }
                ResourceStateOp::UpdateFence { fence } => {
                    updated_fences.insert(fence);
                    outcome.fence_updates.push(fence);
                }
                ResourceStateOp::WaitForFence { fence } => {
                    if updated_fences.contains(&fence) {
                        return Err(log_error(
                            index,
                            "resource state fence",
                            format!(
                                "waitForFence:{fence} follows updateFence:{fence} in the same encoder; MTLResourceStateCommandEncoder.h:93,101 forbids waiting on a fence after updating it"
                            ),
                        ));
                    }
                    outcome.fence_waits.push(fence);
                }
                ResourceStateOp::MoveMappings {
                    source,
                    source_slice,
                    source_level,
                    source_origin,
                    source_size,
                    destination,
                    destination_slice,
                    destination_level,
                    destination_origin,
                } => {
                    let moved = textures
                        .move_mappings(
                            source,
                            MoveRegion {
                                slice: source_slice,
                                level: source_level,
                                origin: source_origin,
                            },
                            source_size,
                            destination,
                            MoveRegion {
                                slice: destination_slice,
                                level: destination_level,
                                origin: destination_origin,
                            },
                        )
                        .map_err(|error| log_error(index, error.operation, error.detail))?;
                    outcome.tiles_moved += moved;
                    outcome.mapping_operations += 1;
                }
            }
        }

        outcome.textures = textures;
        Ok(outcome)
    }
}

/// Result of replaying a [`ResourceStateLog`].
#[derive(Debug)]
pub struct ReplayOutcome {
    /// Texture state after every operation.
    pub textures: SparseTextureSet,
    /// Mapping and move operations applied.
    pub mapping_operations: usize,
    /// Tiles that changed from unmapped to mapped.
    pub tiles_mapped: usize,
    /// Tiles that changed from mapped to unmapped.
    pub tiles_unmapped: usize,
    /// Tiles whose mapping moved to an unmapped destination.
    pub tiles_moved: usize,
    /// Fences updated, in log order.
    pub fence_updates: Vec<u64>,
    /// Fences waited on, in log order.
    pub fence_waits: Vec<u64>,
}

/// A named set of sparse textures that a log is replayed against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SparseTextureSet {
    textures: BTreeMap<u64, SparseTextureState>,
}

impl SparseTextureSet {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            textures: BTreeMap::new(),
        }
    }

    /// Add a texture under `id`; a live id is refused so state is never
    /// silently replaced.
    pub fn insert(&mut self, id: u64, desc: SparseTextureDesc) -> Result<(), MetalError> {
        if self.textures.contains_key(&id) {
            return Err(MetalError::new(
                "sparse texture set",
                format!("texture {id} is already registered"),
            ));
        }
        self.textures.insert(id, SparseTextureState::new(desc)?);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, id: u64) -> Option<&SparseTextureState> {
        self.textures.get(&id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.textures.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.textures.is_empty()
    }

    /// Apply a mapping move between two textures. The destination texture is
    /// checked first for the compatibility rules at
    /// `MTLResourceStateCommandEncoder.h:107-120`: same heap and matching
    /// format, type, sample count, usage and resource options. A mapping moves
    /// only into an unmapped destination tile.
    fn move_mappings(
        &mut self,
        source_id: u64,
        source: MoveRegion,
        size: [usize; 3],
        destination_id: u64,
        destination: MoveRegion,
    ) -> Result<usize, MetalError> {
        if source_id == destination_id {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "source and destination must be different textures",
            ));
        }
        let source_layout = self
            .textures
            .get(&source_id)
            .ok_or_else(|| {
                MetalError::new(
                    "sparse texture mapping move",
                    format!("unknown source texture {source_id}"),
                )
            })?
            .layout
            .clone();
        let destination_layout = self
            .textures
            .get(&destination_id)
            .ok_or_else(|| {
                MetalError::new(
                    "sparse texture mapping move",
                    format!("unknown destination texture {destination_id}"),
                )
            })?
            .layout
            .clone();

        if source_layout.desc.heap != destination_layout.desc.heap {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "textures must come from the same sparse heap",
            ));
        }
        if source_layout.desc.compatibility != destination_layout.desc.compatibility {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "textures must have matching format, type, sample count, usage and resource options",
            ));
        }
        if source_layout.desc.tile != destination_layout.desc.tile {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "textures must have the same sparse tile extent",
            ));
        }

        let source_target = source_layout.region_target(
            source.slice,
            source.level,
            PixelRegion::new(source.origin, size),
        )?;
        let destination_target = destination_layout.region_target(
            destination.slice,
            destination.level,
            PixelRegion::new(destination.origin, size),
        )?;
        if source_target.tail != destination_target.tail {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "a packed tail mapping cannot move into or out of tiled levels",
            ));
        }
        if source_target.tiles != destination_target.tiles {
            return Err(MetalError::new(
                "sparse texture mapping move",
                "source and destination regions cover different tile counts",
            ));
        }

        // Both textures are present and validated. Remove the destination so
        // the source can be borrowed mutably, then always put it back.
        let mut destination_state = self.textures.remove(&destination_id).ok_or_else(|| {
            MetalError::new(
                "sparse texture mapping move",
                format!("unknown destination texture {destination_id}"),
            )
        })?;
        let Some(source_state) = self.textures.get_mut(&source_id) else {
            self.textures.insert(destination_id, destination_state);
            return Err(MetalError::new(
                "sparse texture mapping move",
                format!("unknown source texture {source_id}"),
            ));
        };
        let moved = move_between(
            source_state,
            &mut destination_state,
            source_target,
            destination_target,
        );
        self.textures.insert(destination_id, destination_state);
        moved
    }
}

#[derive(Debug, Clone, Copy)]
struct MoveRegion {
    slice: usize,
    level: u32,
    origin: [usize; 3],
}

fn move_between(
    source: &mut SparseTextureState,
    destination: &mut SparseTextureState,
    source_target: RegionTarget,
    destination_target: RegionTarget,
) -> Result<usize, MetalError> {
    if source_target.tail {
        if source.tail_mapped[source_target.slice]
            && !destination.tail_mapped[destination_target.slice]
        {
            destination.tail_mapped[destination_target.slice] = true;
            source.tail_mapped[source_target.slice] = false;
            return Ok(1);
        }
        return Ok(0);
    }

    let source_grid = source.layout.levels[source_target.level as usize];
    let destination_grid = destination.layout.levels[destination_target.level as usize];
    let source_base = source_target.slice * source.layout.tiles_per_slice + source_grid.tile_offset;
    let destination_base = destination_target.slice * destination.layout.tiles_per_slice
        + destination_grid.tile_offset;
    let mut moved = 0;
    for z in 0..source_target.tiles[2] {
        for y in 0..source_target.tiles[1] {
            for x in 0..source_target.tiles[0] {
                let source_index = source_base
                    + ((source_target.origin_tiles[2] + z) * source_grid.tiles_y
                        + source_target.origin_tiles[1]
                        + y)
                        * source_grid.tiles_x
                    + source_target.origin_tiles[0]
                    + x;
                let destination_index = destination_base
                    + ((destination_target.origin_tiles[2] + z) * destination_grid.tiles_y
                        + destination_target.origin_tiles[1]
                        + y)
                        * destination_grid.tiles_x
                    + destination_target.origin_tiles[0]
                    + x;
                if source.mapped[source_index] && !destination.mapped[destination_index] {
                    destination.mapped[destination_index] = true;
                    source.mapped[source_index] = false;
                    moved += 1;
                }
            }
        }
    }
    Ok(moved)
}

fn log_error(index: usize, operation: &'static str, detail: impl Into<String>) -> MetalError {
    MetalError::new(operation, format!("operation {index}: {}", detail.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture_desc(width: usize, height: usize, mips: u32) -> SparseTextureDesc {
        SparseTextureDesc {
            width,
            height,
            depth: 1,
            mips,
            array_layers: 1,
            tile: TileExtent {
                width: 64,
                height: 64,
                depth: 1,
            },
            tile_bytes: 64 * 64 * 4,
            first_mipmap_in_tail: None,
            heap: 1,
            compatibility: TextureCompatibility {
                pixel_format: 70,
                texture_type: 2,
                sample_count: 1,
                usage: 1,
                resource_options: 0,
            },
        }
    }

    fn region(origin: [usize; 3], size: [usize; 3]) -> PixelRegion {
        PixelRegion::new(origin, size)
    }

    #[test]
    fn layout_counts_tiles_per_mip_and_packs_the_tail() {
        let layout = SparseTextureLayout::new(texture_desc(256, 256, 4)).unwrap();
        // 256, 128, 64, 32 pixels: 16, 4, 1, 1 tiles of 64x64.
        assert_eq!(layout.level_tile_counts(0).unwrap(), Some([4, 4, 1]));
        assert_eq!(layout.level_tile_counts(1).unwrap(), Some([2, 2, 1]));
        assert_eq!(layout.level_tile_counts(2).unwrap(), Some([1, 1, 1]));
        assert_eq!(layout.level_tile_counts(3).unwrap(), Some([1, 1, 1]));
        assert_eq!(layout.tiles_per_slice(), 22);
        assert!(!layout.has_tail());

        let mut tailed = texture_desc(256, 256, 4);
        tailed.first_mipmap_in_tail = Some(3);
        let layout = SparseTextureLayout::new(tailed).unwrap();
        assert!(layout.has_tail());
        // Levels 0..2 keep their tiles; level 3 is the packed tail.
        assert_eq!(layout.level_tile_counts(2).unwrap(), Some([1, 1, 1]));
        assert_eq!(layout.level_tile_counts(3).unwrap(), None);
        assert_eq!(layout.tiles_per_slice(), 21);
    }

    #[test]
    fn region_validation_checks_bounds_alignment_and_mip_extent() {
        let state = SparseTextureState::new(texture_desc(200, 128, 2)).unwrap();
        // Whole mip: 200x128 is 4x2 tiles of 64 (the last column is partial).
        assert_eq!(
            state
                .layout()
                .region_target(0, 0, region([0, 0, 0], [200, 128, 1]))
                .unwrap()
                .tiles,
            [4, 2, 1]
        );
        // A partial edge tile is allowed only when the region reaches the edge.
        assert!(
            state
                .layout()
                .region_target(0, 0, region([192, 0, 0], [8, 64, 1]))
                .is_ok()
        );
        assert!(
            state
                .layout()
                .region_target(0, 0, region([192, 0, 0], [64, 64, 1]))
                .is_err()
        );
        // Unaligned origin, zero size, out-of-bounds level and slice are refused.
        assert!(
            state
                .layout()
                .region_target(0, 0, region([1, 0, 0], [64, 64, 1]))
                .is_err()
        );
        assert!(
            state
                .layout()
                .region_target(0, 0, region([0, 0, 0], [0, 64, 1]))
                .is_err()
        );
        assert!(
            state
                .layout()
                .region_target(0, 2, region([0, 0, 0], [1, 1, 1]))
                .is_err()
        );
        assert!(
            state
                .layout()
                .region_target(1, 0, region([0, 0, 0], [64, 64, 1]))
                .is_err()
        );
    }

    #[test]
    fn replay_applies_mapping_idempotently_and_counts_changes() {
        let mut textures = SparseTextureSet::new();
        textures.insert(1, texture_desc(256, 256, 1)).unwrap();

        let mut log = ResourceStateLog::new();
        log.push(ResourceStateOp::UpdateMapping {
            texture: 1,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: region([0, 0, 0], [256, 256, 1]),
        })
        .unwrap();
        // Mapping an already mapped tile changes nothing.
        log.push(ResourceStateOp::UpdateMapping {
            texture: 1,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: region([0, 0, 0], [128, 128, 1]),
        })
        .unwrap();
        log.push(ResourceStateOp::UpdateMapping {
            texture: 1,
            mode: SparseMappingMode::Unmap,
            slice: 0,
            level: 0,
            region: region([0, 0, 0], [128, 128, 1]),
        })
        .unwrap();

        let outcome = log.replay(&textures).unwrap();
        assert_eq!(outcome.mapping_operations, 3);
        assert_eq!(outcome.tiles_mapped, 16);
        assert_eq!(outcome.tiles_unmapped, 4);
        let state = outcome.textures.get(1).unwrap();
        assert_eq!(state.mapped_tile_count(), 12);
        assert_eq!(state.mapped_bytes(), 12_u64 * 64 * 64 * 4);
        assert!(!state.tile_mapped(0, 0, [0, 0, 0]).unwrap());
        assert!(state.tile_mapped(0, 0, [3, 3, 0]).unwrap());
    }

    #[test]
    fn replay_refuses_wait_after_update_in_the_same_encoder() {
        let textures = SparseTextureSet::new();
        let mut log = ResourceStateLog::new();
        log.push(ResourceStateOp::UpdateFence { fence: 7 }).unwrap();
        log.push(ResourceStateOp::WaitForFence { fence: 7 })
            .unwrap();
        let error = log.replay(&textures).unwrap_err();
        assert_eq!(error.operation, "resource state fence");

        // Waiting on a fence updated elsewhere, then updating it, is fine.
        let mut log = ResourceStateLog::new();
        log.push(ResourceStateOp::WaitForFence { fence: 8 })
            .unwrap();
        log.push(ResourceStateOp::UpdateFence { fence: 8 }).unwrap();
        let outcome = log.replay(&textures).unwrap();
        assert_eq!(outcome.fence_waits, vec![8]);
        assert_eq!(outcome.fence_updates, vec![8]);
    }

    #[test]
    fn move_mappings_fills_only_unmapped_destination_tiles() {
        let mut textures = SparseTextureSet::new();
        textures.insert(1, texture_desc(128, 128, 1)).unwrap();
        textures.insert(2, texture_desc(128, 128, 1)).unwrap();
        let mut log = ResourceStateLog::new();
        log.push(ResourceStateOp::UpdateMapping {
            texture: 1,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: region([0, 0, 0], [128, 128, 1]),
        })
        .unwrap();
        log.push(ResourceStateOp::UpdateMapping {
            texture: 2,
            mode: SparseMappingMode::Map,
            slice: 0,
            level: 0,
            region: region([0, 0, 0], [64, 64, 1]),
        })
        .unwrap();
        log.push(ResourceStateOp::MoveMappings {
            source: 1,
            source_slice: 0,
            source_level: 0,
            source_origin: [0, 0, 0],
            source_size: [128, 128, 1],
            destination: 2,
            destination_slice: 0,
            destination_level: 0,
            destination_origin: [0, 0, 0],
        })
        .unwrap();
        let outcome = log.replay(&textures).unwrap();
        // Four source tiles, three destinations still unmapped.
        assert_eq!(outcome.tiles_moved, 3);
        assert_eq!(outcome.textures.get(1).unwrap().mapped_tile_count(), 1);
        assert_eq!(outcome.textures.get(2).unwrap().mapped_tile_count(), 4);

        // A heap mismatch is refused before any mapping moves.
        let mut other_heap = texture_desc(128, 128, 1);
        other_heap.heap = 2;
        textures.insert(3, other_heap).unwrap();
        let mut log = ResourceStateLog::new();
        log.push(ResourceStateOp::MoveMappings {
            source: 1,
            source_slice: 0,
            source_level: 0,
            source_origin: [0, 0, 0],
            source_size: [64, 64, 1],
            destination: 3,
            destination_slice: 0,
            destination_level: 0,
            destination_origin: [0, 0, 0],
        })
        .unwrap();
        let error = log.replay(&textures).unwrap_err();
        assert_eq!(error.operation, "sparse texture mapping move");
    }
}
