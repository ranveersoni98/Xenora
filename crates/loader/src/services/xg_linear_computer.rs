// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental native-name boundary for bounded explicit linear 1D/2D
//! textures. No tiled formats, arbitrary resource layouts or GPU simulation.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::PROCESS_HEAP;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const DLL: &str = "xg_xs.dll";
const PRIVATE: &str = "xenora_xg_linear_computer.dll";
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const UNSUPPORTED: u64 = 0x80004001;
const OOM: u64 = 0x8007000e;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const SLOTS: [&str; 12] = [
    "AddRef",
    "Release",
    "GetResourceLayout",
    "GetSize",
    "GetAlignment",
    "GetMipOffset",
    "GetTexelOffset",
    "Reserved7",
    "CopyInto",
    "CopyFrom",
    "GetResourceTiling",
    "Reserved11",
];
// Internal address computer: explicit host-selected mode, not an Xbox enum.
// AMD standard modes were measured against public Mesa AddrLib at
// aef7195d4f0eb45087c1d3c2baa596595efe6d96 (zero XOR, one subresource).
// Guest layout selection and guest layout serialization remain separate.
#[derive(Clone, Copy, Debug)]
struct SurfaceComputer {
    layout: xenora_texture::TiledSurfaceLayout,
    pitch_bytes: u64,
    alignment: u64,
    width: u64,
    height: u32,
}

impl SurfaceComputer {
    fn new(
        width: u64,
        height: u32,
        element: u64,
        swizzle: xenora_texture::SwizzleMode,
    ) -> Option<Self> {
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
        let elem = ElementLayout::from_bytes(usize::try_from(element).ok()?).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let (surface_width, alignment) = match swizzle {
            SwizzleMode::Linear => {
                let pitch = width.checked_mul(element)?.checked_add(255)? & !255;
                (pitch / element, 256)
            }
            SwizzleMode::Micro256BS => (width, 256),
            SwizzleMode::Block4KBS => (width, 4096),
            SwizzleMode::Block64KBS => (width, 65536),
            // Unmeasured modes are not part of this backend.
            _ => return None,
        };
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: usize::try_from(surface_width).ok()?,
            height: usize::try_from(height).ok()?,
            element: elem,
            swizzle,
            pipe_bank_xor: 0,
        })
        .ok()?;
        let (tile_width, _) = layout.tile_extent_elements();
        let tw = u64::try_from(tile_width).ok()?;
        let pitch_bytes = surface_width
            .div_ceil(tw)
            .checked_mul(tw)?
            .checked_mul(element)?;
        Some(Self {
            layout,
            pitch_bytes,
            alignment,
            width,
            height,
        })
    }

    fn size(self) -> u64 {
        self.layout.tiled_byte_len() as u64
    }

    fn texel(self, x: u64, y: u64) -> Option<u64> {
        if x >= self.width || y >= u64::from(self.height) {
            return None;
        }
        self.layout
            .element_offset(usize::try_from(x).ok()?, usize::try_from(y).ok()?)
            .ok()
            .map(|v| v as u64)
    }
}

// Documented D3D12_RESOURCE_FLAGS bits that do not alter standard-swizzle or
// linear layout. Unknown bits (including Xbox 0x300000) are explicitly rejected.
const SUPPORTED_RESOURCE_FLAGS: u32 = 0x1 | 0x4 | 0x8 | 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceLayout {
    dim: u32,
    swizzle: xenora_texture::SwizzleMode,
    width: u64,
    height: u32,
    layers: u16,
    mips: u16,
    element: u64,
    pitch: u64,
    alignment: u64,
    layer_bytes: u64,
    total_bytes: u64,
}

fn swizzle_from_guest_layout(
    dim: u32,
    layout: u32,
) -> Result<(xenora_texture::SwizzleMode, u32), u64> {
    use xenora_texture::SwizzleMode;
    match (dim, layout) {
        (2 | 3, 1 | 0x100) => Ok((SwizzleMode::Linear, 0x100)),
        (3, 0x101) => Ok((SwizzleMode::Micro256BS, 0x101)),
        (3, 0x105) => Ok((SwizzleMode::Block4KBS, 0x105)),
        (3, 0x109) => Ok((SwizzleMode::Block64KBS, 0x109)),
        _ => Err(UNSUPPORTED),
    }
}

pub(super) fn experimental_xg_enabled() -> bool {
    std::env::var("XENORA_EXPERIMENTAL_XG_FLAGS").is_ok_and(|v| v == "1")
}

// Bounded host experiment. Does not define authentic console
// resource flag semantics.
pub(super) fn experimental_r8_mode(d: &[u8; 56]) -> Option<u32> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());

    if w(0) == 3
        && matches!(q(8), 0 | 4096 | 65536)
        && q(16) == 256
        && w(24) == 128
        && h(28) == 1
        && h(30) == 1
        && w(32) == 61
        && w(36) == 1
        && w(40) == 0
        && matches!(w(44), 0 | 0x105 | 0x109)
        && w(48) == 0x300000
    {
        match (w(44), q(8)) {
            (0, 0 | 4096) => Some(0x105),
            (0, 65536) => Some(0x109),
            (0x105, 0 | 4096) => Some(0x105),
            (0x109, 0 | 65536) => Some(0x109),
            _ => None,
        }
    } else {
        None
    }
}

// PHOENIX_GRAPHICS_BATCH_V4: share the same bounded layout decision across
// suggestion, texture-computer creation and resource allocation. The new
// case is a candidate host layout for the observed single-texel RGBA8
// descriptor, not a claim of authentic Xbox flag/swizzle semantics.

// V19: the six-face 1x1 RGBA8 startup descriptor uses the same bounded
// standard-swizzle policy as the existing single-face texture. No claim of
// hardware-identical Xbox tiling. Each face has its own complete 4 KiB tile.
pub(super) fn phoenix_v19_cube_mode(d: &[u8; 56]) -> Option<u32> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    if w(0) != 3
        || q(16) != 1
        || w(24) != 1
        || !matches!(w(28), 0x0001_0006 | 0x0001_000c)
        || w(32) != 28
        || w(36) != 1
        || w(40) != 0
        || w(48) != 0x300000
    {
        return None;
    }
    // Deliberately restrict this newly observed shape to the 4 KiB mode.
    // Do not silently substitute a different tile layout for explicit requests.
    if matches!(q(8), 0 | 4096) && matches!(w(44), 0 | 0x105) {
        Some(0x105)
    } else {
        None
    }
}

/// Read every face from its own verified XG subresource. No cube sampler or
/// Metal texture is manufactured by this host-side readback operation.
#[cfg(test)]
fn phoenix_v19_cube_faces(m: &crate::memory::GuestMemory, base: u64) -> Result<[[u8; 4]; 6], u64> {
    const BYTES: u64 = 6 * 4096;
    if base == 0 || base % 4096 != 0 || base.checked_add(BYTES).is_none() {
        return Err(INVALID);
    }
    if !m.cxxviii_is_physical_span(base, BYTES) && m.clxxvii_sparse_backing(base, BYTES).is_none() {
        return Err(INVALID);
    }
    let mut faces = [[0u8; 4]; 6];
    for (i, face) in faces.iter_mut().enumerate() {
        m.read_bytes(base + i as u64 * 4096, face)
            .map_err(|_| INVALID)?;
    }
    Ok(faces)
}

// V21: one independent standard 4 KiB tile per singleton array layer.
// This is the existing opt-in host layout, not a verified hardware swizzle.
pub(super) fn phoenix_v21_array_mode(d: &[u8; 56]) -> Option<u32> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let layers = w(28) & 0xffff;
    if w(0) != 3
        || q(16) != 1
        || w(24) != 1
        || w(28) >> 16 != 1
        || !(2..=64).contains(&layers)
        || w(32) != 28
        || w(36) != 1
        || w(40) != 0
        || w(48) != 0x300000
    {
        return None;
    }
    if matches!(q(8), 0 | 4096) && matches!(w(44), 0 | 0x105) {
        Some(0x105)
    } else {
        None
    }
}

// V22: bounded one-row sRGB host-layout candidate. No claim of Xbox tiling.
// Preserve the existing 64 KiB placement contract even for small requests.
pub(super) fn phoenix_v22_1d_mode(d: &[u8; 56]) -> Option<u32> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    if w(0) == 2
        && (1..=16384).contains(&q(16))
        && w(24) == 1
        && w(28) == 0x10001
        && w(32) == 29
        && w(36) == 1
        && w(40) == 0
        && w(48) == 0x300000
        && matches!(q(8), 0 | 4096 | 65536)
        && matches!(w(44), 0 | 1 | 0x100)
    {
        Some(0x100)
    } else {
        None
    }
}

pub(super) fn phoenix_v4_surface_mode(d: &[u8; 56]) -> Option<u32> {
    if let Some(mode) = phoenix_v22_1d_mode(d) {
        return Some(mode);
    }
    if let Some(mode) = phoenix_v21_array_mode(d) {
        return Some(mode);
    }
    if let Some(mode) = phoenix_v19_cube_mode(d) {
        return Some(mode);
    }
    if let Some(mode) = experimental_r8_mode(d) {
        return Some(mode);
    }
    if let Some(mode) = phoenix_v36_linear_2d_mode(d) {
        return Some(mode);
    }
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
    // PHOENIX_NATIVE_BATCH_V10: a singleton 3D texture has exactly one
    // texel and one subresource. Reuse the experimental standard tile model
    // only for this degenerate volume, not general 3D swizzling.
    if !matches!(w(0), 3 | 4)
        || q(16) != 1
        || w(24) != 1
        || h(28) != 1
        || h(30) != 1
        || !matches!(w(32), 28 | 29 | 30 | 41 | 42 | 43 | 87 | 91)
        || w(36) != 1
        || w(40) != 0
        || w(48) != 0x300000
    {
        return None;
    }
    match (w(44), q(8)) {
        // Default follows the existing standard 4 KiB sampled-texture policy.
        (0 | 0x105, 0 | 4096) => Some(0x105),
        (0 | 0x109, 65536) | (0x109, 0) => Some(0x109),
        _ => None,
    }
}

/// PHOENIX_V36: the observed startup path asks the host to suggest a layout
/// for a `TEXTURE2D` whose resource flags (`0x300000`) have no verified
/// meaning. The host cannot derive a hardware tile from an unknown flag set,
/// so the experimental policy suggests the explicit linear layout that the
/// bounded texture computer already implements, and then accepts that layout
/// when the guest passes it back. This is a host layout policy, not a claim
/// about console tiling or flag semantics (evidence class U).
/// Wave-34 measured the same shape at dimension 3 (TEXTURE2D:
/// 2048x2048 fmt65, 1024x1024 fmt65, 128x72 fmt41 mips=7, all layout
/// 0x100/flags 0x300000/alignment 0): the guest dereferenced the null
/// computer output after E_NOTIMPL, so dimension 3 is admitted under the
/// same bounds the parser itself enforces.
fn phoenix_v36_linear_2d_mode(d: &[u8; 56]) -> Option<u32> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
    let dim = w(0);
    let height = w(24);
    if !matches!(dim, 2 | 3)
        || q(16) == 0
        || q(16) > 16384
        || height == 0
        || (dim == 2 && height != 1)
        || (dim == 3 && height > 16384)
        || h(28) == 0
        || h(28) > 2048
        || (dim == 3 && (h(28) != 1 || w(44) != 0x100))
        || h(30) == 0
        || w(32) == 0
        || w(36) != 1
        || w(40) != 0
        || w(48) != 0x300000
        || !matches!(w(44), 0 | 1 | 0x100)
        || !matches!(q(8), 0 | 4096 | 65536)
    {
        return None;
    }
    Some(0x100)
}

pub(super) fn phoenix_v4_surface_allocation(d: &[u8; 56]) -> Option<(u64, u64)> {
    phoenix_v4_surface_mode(d)?;
    parse_with_policy(d, true)
        .ok()
        .map(|(l, _)| (l.total_bytes, l.alignment))
}

fn parse(d: &[u8; 56]) -> Result<(SurfaceLayout, u32), u64> {
    parse_with_policy(d, false)
}

fn parse_with_policy(d: &[u8; 56], experimental: bool) -> Result<(SurfaceLayout, u32), u64> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
    let dim = w(0);
    let width = q(16);
    let height = w(24);
    let layers = h(28);
    let mips = h(30);
    if !matches!(dim, 2 | 3) && !(dim == 4 && experimental && phoenix_v4_surface_mode(d).is_some())
    {
        return Err(UNSUPPORTED);
    }
    if width == 0
        || width > 16384
        || height == 0
        || (dim == 2 && height != 1)
        || (dim == 3 && height > 16384)
        || layers == 0
        || layers > 2048
        || mips == 0
    {
        return Err(INVALID);
    }
    let max_dim = width.max(u64::from(height));
    if u32::from(mips) > 64 - max_dim.leading_zeros() {
        return Err(INVALID);
    }
    let experimental_mode = if experimental {
        phoenix_v4_surface_mode(d)
    } else {
        None
    };

    let (swizzle, canonical_layout) = swizzle_from_guest_layout(
        // One-texel volume uses the existing candidate tile, but retain
        // dimension 4 in the serialized resource layout and descriptor.
        if dim == 4 { 3 } else { dim },
        experimental_mode.unwrap_or(w(44)),
    )?;

    if w(36) != 1
        || w(40) != 0
        || ((w(48) & !SUPPORTED_RESOURCE_FLAGS) != 0 && experimental_mode.is_none())
    {
        return Err(UNSUPPORTED);
    }
    let element = match w(32) {
        2 => 16,
        10 => 8,
        28 | 29 | 30 | 41 | 42 | 43 | 87 | 91 => 4,
        49 | 54 | 56 => 2,
        61 | 65 => 1,
        _ => return Err(UNSUPPORTED),
    };
    let base = SurfaceComputer::new(width, height, element, swizzle).ok_or(INVALID)?;
    let pitch = base.pitch_bytes;
    let phoenix_v22 = experimental && phoenix_v22_1d_mode(d).is_some();
    let alignment = if phoenix_v22 { 65536 } else { base.alignment };
    if q(8) != 0 && q(8) != alignment && q(8) != 65536 && !(phoenix_v22 && q(8) == 4096) {
        return Err(UNSUPPORTED);
    }
    let mut layer_bytes = 0u64;
    for mip in 0..mips {
        let mw = (width >> mip).max(1);
        let mh = if dim == 3 { (height >> mip).max(1) } else { 1 };
        let level = SurfaceComputer::new(mw, mh, element, swizzle).ok_or(INVALID)?;
        layer_bytes = layer_bytes.checked_add(level.size()).ok_or(INVALID)?;
    }
    if phoenix_v22 {
        layer_bytes = layer_bytes.checked_add(alignment - 1).ok_or(INVALID)? & !(alignment - 1);
    }
    let total_bytes = layer_bytes.checked_mul(u64::from(layers)).ok_or(INVALID)?;
    Ok((
        SurfaceLayout {
            dim,
            swizzle,
            width,
            height,
            layers,
            mips,
            element,
            pitch,
            alignment,
            layer_bytes,
            total_bytes,
        },
        canonical_layout,
    ))
}

// Shared admission for the bounded linear and standard-swizzle service subset.
pub(super) fn validate_descriptor(d: &[u8; 56]) -> Result<u32, u64> {
    parse(d).map(|(_, canonical)| canonical)
}

#[allow(dead_code)]
pub(crate) fn compute_surface_allocation(d: &[u8; 56]) -> Option<(u64, u64)> {
    // Alloc2 display layout words 0x102/0x106/0x10A (0x100 | AddrLib modes
    // 2/6/10 = SW_256B_D/SW_4KB_D/SW_64KB_D; public GFX10 models group them
    // with the standard modes 1/5/9 by block size: 256 B/4 KiB/64 KiB).
    // Their tile byte counts and alignments are therefore the same
    // per-mip padded totals `parse` computes for the standard counterpart,
    // so sizing reuses that computation with only the layout word swapped.
    // Allocation metadata only: the intra-tile element-offset pattern of a
    // display mode differs from the standard mode, and `parse` (the texture
    // computer / layout-serialization path) still rejects these words, so
    // no detile or texel-offset claim is made for them here. Every other
    // `parse` bound (2D dimension, single sample, element-format subset,
    // resource flags, requested alignment) applies unchanged.
    let layout = u32::from_le_bytes(d[44..48].try_into().unwrap());
    let standard_equivalent: u32 = match layout {
        0x102 => 0x101,
        0x106 => 0x105,
        0x10a => 0x109,
        _ => {
            return parse(d)
                .ok()
                .map(|(layout, _)| (layout.total_bytes, layout.alignment));
        }
    };
    let mut equivalent = *d;
    equivalent[44..48].copy_from_slice(&standard_equivalent.to_le_bytes());
    parse(&equivalent)
        .ok()
        .map(|(layout, _)| (layout.total_bytes, layout.alignment))
}

pub(super) fn experimental_r8_allocation(d: &[u8; 56]) -> Option<(u64, u64)> {
    experimental_r8_mode(d)?;
    parse_with_policy(d, true)
        .ok()
        .map(|(l, _)| (l.total_bytes, l.alignment))
}

impl SurfaceLayout {
    fn mip_layout(self, mip: u32) -> Option<(u64, u64, u32)> {
        if mip >= u32::from(self.mips) {
            return None;
        }
        let mut offset = 0u64;
        for level in 0..mip {
            let lw = (self.width >> level).max(1);
            let lh = if self.dim == 3 {
                (self.height >> level).max(1)
            } else {
                1
            };
            let surface = SurfaceComputer::new(lw, lh, self.element, self.swizzle)?;
            offset = offset.checked_add(surface.size())?;
        }
        let mw = (self.width >> mip).max(1);
        let mh = if self.dim == 3 {
            (self.height >> mip).max(1)
        } else {
            1
        };
        Some((offset, mw, mh))
    }

    fn mip_offset(self, plane: u32, mip: u32) -> Option<u64> {
        if plane != 0 {
            return None;
        }
        self.mip_layout(mip).map(|(offset, _, _)| offset)
    }

    fn texel(self, plane: u32, mip: u32, x: u64, y: u64, slice: u64, sample: u64) -> Option<u64> {
        if plane != 0 || slice >= u64::from(self.layers) || sample != 0 {
            return None;
        }
        let (mip_off, mw, mh) = self.mip_layout(mip)?;
        if x >= mw || y >= u64::from(mh) {
            return None;
        }
        let surface = SurfaceComputer::new(mw, mh, self.element, self.swizzle)?;
        let in_mip = surface.texel(x, y)?;
        let slice_off = slice.checked_mul(self.layer_bytes)?;
        slice_off.checked_add(mip_off)?.checked_add(in_mip)
    }

    // Serialize the bounded layout. This layout is based on the reported
    // public XCL interface, not a certified SDK ABI.
    fn layout(self) -> Vec<u8> {
        let mut b = vec![0; 0x1b40];
        fn q(b: &mut [u8], o: usize, n: u64) {
            b[o..o + 8].copy_from_slice(&n.to_le_bytes());
        }
        fn w(b: &mut [u8], o: usize, n: u32) {
            b[o..o + 4].copy_from_slice(&n.to_le_bytes());
        }
        q(&mut b, 0, self.total_bytes);
        q(&mut b, 8, self.alignment);
        w(&mut b, 16, 1);
        w(&mut b, 20, u32::from(self.mips));
        w(&mut b, 0x1b38, self.dim);
        let p = 0x18;
        w(&mut b, p, 1);
        q(&mut b, p + 8, self.total_bytes);
        q(&mut b, p + 0x10, self.total_bytes);
        q(&mut b, p + 0x20, self.alignment);
        w(&mut b, p + 0x28, self.element as u32);
        w(&mut b, p + 0x2c, 1);
        let r = p + 0x38;
        let padded = (self.pitch / self.element) as u32;
        q(&mut b, r, self.total_bytes);
        q(&mut b, r + 0x10, self.layer_bytes);
        for (o, v) in [
            (0x18, padded),
            (0x1c, self.pitch as u32),
            (0x20, self.alignment as u32),
            (0x24, padded),
            (0x28, self.height),
            (0x2c, 1),
            (0x30, self.width as u32),
            (0x34, self.height),
            (0x38, self.width as u32),
            (0x3c, self.height),
            (0x40, u32::from(self.layers)),
            (0x44, 1),
            (0x60, 1),
        ] {
            w(&mut b, r + o, v);
        }
        if self.mips == 1 {
            let padded_rows = if self.dim == 2 {
                1
            } else {
                self.layer_bytes / self.pitch
            };

            w(&mut b, r + 0x28, padded_rows as u32);
            w(
                &mut b,
                r + 0x48,
                match self.swizzle {
                    xenora_texture::SwizzleMode::Linear => 0,
                    xenora_texture::SwizzleMode::Micro256BS => 1,
                    xenora_texture::SwizzleMode::Block4KBS => 5,
                    xenora_texture::SwizzleMode::Block64KBS => 9,
                    _ => unreachable!("unsupported surface mode"),
                },
            );
        }
        b
    }
}
// PHOENIX_GRAPHICS_BATCH_V7: checked, staged copies for the existing standard
// surface model. These are host-layout operations, not arbitrary Xbox tiling.
fn phoenix_v7_copy_surface(
    layout: SurfaceLayout,
    m: &mut crate::memory::GuestMemory,
    tiled: u64,
    linear: u64,
    plane: u64,
    subresource: u64,
    row: u64,
    depth: u64,
    into: bool,
) -> Result<(), u64> {
    const CAP: u64 = 64 * 1024 * 1024;
    if plane != 0 || tiled == 0 || linear == 0 || layout.mips == 0 {
        return Err(INVALID);
    }
    let mip = (subresource % u64::from(layout.mips)) as u32;
    let slice = subresource / u64::from(layout.mips);
    if slice >= u64::from(layout.layers) {
        return Err(INVALID);
    }
    let (offset, width, height) = layout.mip_layout(mip).ok_or(INVALID)?;
    let surface =
        SurfaceComputer::new(width, height, layout.element, layout.swizzle).ok_or(INVALID)?;
    let row_bytes = width.checked_mul(layout.element).ok_or(INVALID)?;
    if row < row_bytes {
        return Err(INVALID);
    }
    let linear_len = row
        .checked_mul(u64::from(height) - 1)
        .and_then(|n| n.checked_add(row_bytes))
        .ok_or(INVALID)?;
    if depth != 0 && depth < linear_len {
        return Err(INVALID);
    }
    let tiled_len = surface.size();
    if tiled_len > CAP || linear_len > CAP {
        return Err(UNSUPPORTED);
    }
    let at = slice
        .checked_mul(layout.layer_bytes)
        .and_then(|v| v.checked_add(offset))
        .and_then(|v| tiled.checked_add(v))
        .ok_or(INVALID)?;
    if !disjoint(at, tiled_len, linear, linear_len) {
        return Err(INVALID);
    }
    let (tn, ln) = (tiled_len as usize, linear_len as usize);
    // Snapshot the source and destination before touching guest memory. Padding
    // stays unchanged, and malformed pointers cannot cause a partial copy.
    let mut tb = Vec::new();
    tb.try_reserve_exact(tn).map_err(|_| OOM)?;
    tb.resize(tn, 0);
    let mut lb = Vec::new();
    lb.try_reserve_exact(ln).map_err(|_| OOM)?;
    lb.resize(ln, 0);
    m.read_bytes(at, &mut tb).map_err(|_| INVALID)?;
    m.read_bytes(linear, &mut lb).map_err(|_| INVALID)?;
    if into {
        m.validate_access(at, tn, "write").map_err(|_| INVALID)?;
    } else {
        m.validate_access(linear, ln, "write")
            .map_err(|_| INVALID)?;
    }
    let e = layout.element as usize;
    for y in 0..u64::from(height) {
        for x in 0..width {
            let t = usize::try_from(surface.texel(x, y).ok_or(INVALID)?).map_err(|_| INVALID)?;
            let l = usize::try_from(y * row + x * layout.element).map_err(|_| INVALID)?;
            if t.checked_add(e).is_none_or(|v| v > tn) || l.checked_add(e).is_none_or(|v| v > ln) {
                return Err(INVALID);
            }
            if into {
                tb[t..t + e].copy_from_slice(&lb[l..l + e]);
            } else {
                lb[l..l + e].copy_from_slice(&tb[t..t + e]);
            }
        }
    }
    if into {
        m.write_bytes(at, &tb).map_err(|_| INVALID)?;
    } else {
        m.write_bytes(linear, &lb).map_err(|_| INVALID)?;
    }
    Ok(())
}
struct Computer {
    refs: u32,
    layout: SurfaceLayout,
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn disjoint(a: u64, n: u64, b: u64, m: u64) -> bool {
    match (a.checked_add(n), b.checked_add(m)) {
        (Some(ae), Some(be)) => ae <= b || be <= a,
        _ => false,
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
    // If a preceding wave has already added the export, retain that owner.
    if registry
        .service_index(DLL, "XGCreateTextureComputer")
        .is_some()
    {
        return;
    }
    let shared = Arc::new(Mutex::new(BTreeMap::<u64, Computer>::new()));
    for (slot, name) in SLOTS.into_iter().enumerate() {
        let shared = Arc::clone(&shared);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            let mut st = shared.lock().expect("XG computer state");
            let c = st.get_mut(&a.rcx).ok_or(LIMIT)?;
            match slot {
                0 => {
                    c.refs = c.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(u64::from(c.refs))
                }
                1 => {
                    c.refs -= 1;
                    let n = c.refs;
                    if n == 0 {
                        st.remove(&a.rcx);
                        if !m.release_heap_allocation(PROCESS_HEAP, a.rcx) {
                            return Err(LIMIT);
                        }
                    }
                    Ok(u64::from(n))
                }
                2 => {
                    if a.rdx == 0 {
                        return Ok(POINTER);
                    }
                    let b = c.layout.layout();
                    if m.validate_access(a.rdx, b.len(), "write").is_err()
                        || !disjoint(a.rcx, 104, a.rdx, b.len() as u64)
                    {
                        return Ok(INVALID);
                    }
                    m.write_bytes(a.rdx, &b).map_err(fault)?;
                    Ok(0)
                }
                3 => Ok(c.layout.total_bytes),
                4 => Ok(c.layout.alignment),
                5 => c.layout.mip_offset(a.rdx as u32, a.r8 as u32).ok_or(LIMIT),
                6 => {
                    let y = a.get(4, m).map_err(fault)?;
                    let slice = a.get(5, m).map_err(fault)?;
                    let sample = a.get(6, m).map_err(fault)?;
                    let bit = a.get(7, m).map_err(fault)?;
                    let offset = c
                        .layout
                        .texel(a.rdx as u32, a.r8 as u32, a.r9, y, slice, sample)
                        .ok_or(LIMIT)?;
                    if bit != 0 {
                        if !disjoint(a.rcx, 104, bit, 4) {
                            return Err(LIMIT);
                        }
                        m.write_u32(bit, 0).map_err(fault)?;
                    }
                    Ok(offset)
                }
                8 | 9 => {
                    // Win64 XG interface: CopyInto(tiled,plane,subresource,linear,row,depth)
                    // CopyFrom(linear,plane,subresource,sample,tiled,row,depth).
                    let (tiled,linear,row,depth) = if slot == 8 {
                        (a.rdx, a.get(4,m).map_err(fault)?, a.get(5,m).map_err(fault)?, a.get(6,m).map_err(fault)?)
                    } else {
                        if a.get(4,m).map_err(fault)? as u32 != 0 { return Ok(UNSUPPORTED); }
                        (a.get(5,m).map_err(fault)?, a.rdx, a.get(6,m).map_err(fault)?, a.get(7,m).map_err(fault)?)
                    };
                    // PHOENIX_COMPUTE_BATCH_V8: pitches are UINT, not pointer-sized.
                    let row=u64::from(row as u32);
                    let depth=u64::from(depth as u32);
                    let result=phoenix_v7_copy_surface(c.layout,m,tiled,linear,a.r8 as u32 as u64,a.r9 as u32 as u64,row,depth,slot==8);
                    if std::env::var_os("XENORA_XG_TRACE").is_some() {
                        eprintln!("[PHOENIX-V7-XG-COPY] slot={slot} row={row} depth={depth} result={result:?}");
                    }
                    Ok(result.err().unwrap_or(0))
                }
                10 => Ok(UNSUPPORTED),
                _ => Err(LIMIT),
            }
        });
    }
    let entries = SLOTS.map(|name| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIVATE, name).expect("XG vtable"))
    });
    registry.register_with_status(
        DLL,
        "XGCreateTextureComputer",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 || a.rdx == 0 {
                return Ok(POINTER);
            }
            if !disjoint(a.rcx, 56, a.rdx, 8) || m.validate_access(a.rdx, 8, "write").is_err() {
                return Ok(INVALID);
            }
            let mut d = [0; 56];
            if m.read_bytes(a.rcx, &mut d).is_err() {
                return Ok(INVALID);
            }
            m.write_u64(a.rdx, 0).map_err(fault)?;
            let parsed = parse_with_policy(
                &d, experimental_xg_enabled()
            );
            if std::env::var_os("XENORA_XG_TRACE").is_some() {
                let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
                let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
                let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
                eprintln!(
                    "[XG] XGCreateTextureComputer dim={} align={} w={} h={} layers={} mips={} fmt={} samples={} layout={:#x} flags={:#x} result={:x?}",
                    w(0), q(8), q(16), w(24), h(28), h(30), w(32), w(36), w(44), w(48),
                    parsed.as_ref().map(|(l, _)| l.total_bytes)
                );
            }
            let layout = match parsed {
                Ok((v, _)) => v,
                Err(e) => return Ok(e),
            };
            let mut st = shared.lock().expect("XG computer state");
            if st.len() >= 128 {
                return Ok(OOM);
            }
            let object = match m.map_heap_allocation(PROCESS_HEAP, 104) {
                Ok(p) => p,
                Err(_) => return Ok(OOM),
            };
            let mut b = Vec::with_capacity(104);
            b.extend_from_slice(&(object + 8).to_le_bytes());
            for e in entries {
                b.extend_from_slice(&e.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(object, &b) {
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            if let Err(e) = m.write_u64(a.rdx, object) {
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            st.insert(object, Computer { refs: 1, layout });
            Ok(0)
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    fn desc() -> [u8; 56] {
        let mut d = [0; 56];
        d[..4].copy_from_slice(&2u32.to_le_bytes());
        d[16..24].copy_from_slice(&65u64.to_le_bytes());
        d[24..28].copy_from_slice(&1u32.to_le_bytes());
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&28u32.to_le_bytes());
        d[36..40].copy_from_slice(&1u32.to_le_bytes());
        d[44..48].copy_from_slice(&0x100u32.to_le_bytes());
        d
    }
    #[test]
    fn phoenix_v36_linear_admits_wave34_2d_shapes() {
        // Measured wave-34 rejects: dim=3, layout 0x100, flags 0x300000,
        // alignment 0. Host policy admits them as linear (evidence U);
        // the strict (non-experimental) parser still refuses the flags.
        for (w16, h24, fmt, mips) in [
            (2048u64, 2048u32, 65u32, 1u16),
            (1024, 1024, 65, 1),
            (128, 72, 41, 7),
        ] {
            let mut d = [0u8; 56];
            d[..4].copy_from_slice(&3u32.to_le_bytes());
            d[16..24].copy_from_slice(&w16.to_le_bytes());
            d[24..28].copy_from_slice(&h24.to_le_bytes());
            d[28..30].copy_from_slice(&1u16.to_le_bytes());
            d[30..32].copy_from_slice(&mips.to_le_bytes());
            d[32..36].copy_from_slice(&fmt.to_le_bytes());
            d[36..40].copy_from_slice(&1u32.to_le_bytes());
            d[44..48].copy_from_slice(&0x100u32.to_le_bytes());
            d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
            let (layout, canonical) = parse_with_policy(&d, true).expect("dim3 linear admitted");
            assert_eq!(canonical, 0x100);
            assert_eq!(layout.swizzle, xenora_texture::SwizzleMode::Linear);
            assert!(
                parse(&d).is_err(),
                "strict parser still refuses 0x300000 flags"
            );
        }
    }

    #[test]
    fn measured_amd_standard_surface_computer() {
        use xenora_texture::SwizzleMode::*;
        // Literal results from the independent AMD R8 256x128 witness.
        // They do NOT identify the Xbox runtime swizzle mode.
        let cases = [
            (Micro256BS, 32768, 256, 16, 256, 32767),
            (Block4KBS, 32768, 4096, 16, 512, 32767),
            (Block64KBS, 65536, 65536, 16, 512, 49151),
        ];
        for (mode, bytes, alignment, y1, x16, last) in cases {
            let c = SurfaceComputer::new(256, 128, 1, mode).unwrap();
            assert_eq!(c.size(), bytes);
            assert_eq!(c.alignment, alignment);
            assert_eq!(c.pitch_bytes, 256);
            assert_eq!(c.texel(0, 1), Some(y1));
            assert_eq!(c.texel(16, 0), Some(x16));
            assert_eq!(c.texel(255, 127), Some(last));
            assert_eq!(c.texel(256, 0), None);
            assert_eq!(c.texel(0, 128), None);
        }
        assert!(SurfaceComputer::new(256, 128, 1, Block64KBZ).is_none());
    }

    #[test]
    fn shared_computer_preserves_padded_linear_rows() {
        use xenora_texture::SwizzleMode::Linear;
        let c = SurfaceComputer::new(65, 2, 4, Linear).unwrap();
        assert_eq!((c.size(), c.alignment, c.pitch_bytes), (1024, 256, 512));
        assert_eq!(c.texel(64, 1), Some(768));
        assert_eq!(c.texel(65, 1), None);
        assert!(SurfaceComputer::new(0, 2, 4, Linear).is_none());
        assert!(SurfaceComputer::new(u64::MAX, 2, 4, Linear).is_none());
    }

    #[test]
    fn phoenix_experimental_xg_flags() {
        let mut d = [0u8; 56];

        d[0..4].copy_from_slice(&3u32.to_le_bytes());
        d[16..24].copy_from_slice(&256u64.to_le_bytes());
        d[24..28].copy_from_slice(&128u32.to_le_bytes());
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&61u32.to_le_bytes());
        d[36..40].copy_from_slice(&1u32.to_le_bytes());
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());

        assert_eq!(parse(&d), Err(UNSUPPORTED));
        assert_eq!(experimental_r8_mode(&d), Some(0x105));

        let (layout, mode) = parse_with_policy(&d, true).unwrap();

        assert_eq!(mode, 0x105);
        assert_eq!(layout.total_bytes, 32768);
        assert_eq!(layout.alignment, 4096);

        assert_eq!(experimental_r8_allocation(&d), Some((32768, 4096)));

        // Requested 4 KiB placement.
        d[8..16].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(experimental_r8_allocation(&d), Some((32768, 4096)));

        // Requested 64 KiB placement.
        d[8..16].copy_from_slice(&65536u64.to_le_bytes());
        assert_eq!(experimental_r8_allocation(&d), Some((65536, 65536)));

        d[8..16].fill(0);

        let metadata = layout.layout();

        // First mip starts at 0x18 + 0x38.
        assert_eq!(
            u32::from_le_bytes(metadata[0x98..0x9c].try_into().unwrap()),
            5
        );

        d[44..48].copy_from_slice(&mode.to_le_bytes());
        assert!(parse_with_policy(&d, true).is_ok());
        assert_eq!(parse(&d), Err(UNSUPPORTED));

        // Neither individual bit nor unrelated masks are admitted.
        for flags in [0x100000u32, 0x200000, 0x700000] {
            d[48..52].copy_from_slice(&flags.to_le_bytes());
            assert_eq!(parse_with_policy(&d, true), Err(UNSUPPORTED));
        }

        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());

        // Reject a different texture format.
        d[32..36].copy_from_slice(&28u32.to_le_bytes());
        assert_eq!(parse_with_policy(&d, true), Err(UNSUPPORTED));
    }

    #[test]
    fn phoenix_v4_rgba8_layout() {
        let mut d = [0u8; 56];
        d[0..4].copy_from_slice(&3u32.to_le_bytes());
        d[16..24].copy_from_slice(&1u64.to_le_bytes());
        d[24..28].copy_from_slice(&1u32.to_le_bytes());
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&28u32.to_le_bytes());
        d[36..40].copy_from_slice(&1u32.to_le_bytes());
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
        assert_eq!(experimental_r8_mode(&d), None);
        assert_eq!(phoenix_v4_surface_mode(&d), Some(0x105));
        let (l, mode) = parse_with_policy(&d, true).unwrap();
        assert_eq!(mode, 0x105);
        assert_eq!(l.element, 4);
        assert_eq!(l.total_bytes, 4096);
        assert_eq!(l.alignment, 4096);
        assert_eq!(l.texel(0, 0, 0, 0, 0, 0), Some(0));
        assert_eq!(l.texel(0, 0, 1, 0, 0, 0), None);
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((4096, 4096)));
        d[8..16].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((4096, 4096)));
        d[44..48].copy_from_slice(&0x105u32.to_le_bytes());
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((4096, 4096)));
        d[8..16].copy_from_slice(&65536u64.to_le_bytes());
        assert_eq!(phoenix_v4_surface_mode(&d), None);
        d[44..48].fill(0);
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((65536, 65536)));
        d[8..16].fill(0);
        for flags in [0x100000u32, 0x200000, 0x700000] {
            d[48..52].copy_from_slice(&flags.to_le_bytes());
            assert!(phoenix_v4_surface_mode(&d).is_none());
            assert!(parse_with_policy(&d, true).is_err());
        }
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        d[16..24].copy_from_slice(&2u64.to_le_bytes());
        assert!(parse_with_policy(&d, true).is_err());
    }

    #[test]
    fn wave34_pitch() {
        assert_eq!(
            parse(&desc()),
            Ok((
                SurfaceLayout {
                    dim: 2,
                    swizzle: xenora_texture::SwizzleMode::Linear,
                    width: 65,
                    height: 1,
                    layers: 1,
                    mips: 1,
                    element: 4,
                    pitch: 512,
                    alignment: 256,
                    layer_bytes: 512,
                    total_bytes: 512,
                },
                0x100
            ))
        );
    }
    #[test]
    fn wave34_reject_tiling() {
        let mut d = desc();
        d[44..48].copy_from_slice(&0x105u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
    }
    #[test]
    fn wave34_linear_2d_multi_mip_and_unknown_layout_rejected() {
        let mut d = desc();
        d[..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
        d[16..24].copy_from_slice(&64u64.to_le_bytes()); // width = 64
        d[24..28].copy_from_slice(&4u32.to_le_bytes()); // height = 4
        d[30..32].copy_from_slice(&2u16.to_le_bytes()); // mips = 2
        let (parsed, _) = parse(&d).unwrap();
        // mip 0: 64*4 = 256 pitch * 4 rows = 1024
        // mip 1: 32*4 = 128 -> aligned 256 pitch * 2 rows = 512
        assert_eq!(parsed.total_bytes, 1536);
        assert_eq!(parsed.mip_offset(0, 0), Some(0));
        assert_eq!(parsed.mip_offset(0, 1), Some(1024));
        assert_eq!(parsed.texel(0, 1, 1, 1, 0, 0), Some(1024 + 256 + 4));

        // Layout == 0 (UNKNOWN) on TEXTURE2D remains unsupported.
        d[44..48].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
    }
    #[test]
    fn critical_standard_swizzle_2d_r8_256x128() {
        let mut d = [0u8; 56];
        d[..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
        d[16..24].copy_from_slice(&256u64.to_le_bytes());
        d[24..28].copy_from_slice(&128u32.to_le_bytes());
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&61u32.to_le_bytes()); // R8_UNORM
        d[36..40].copy_from_slice(&1u32.to_le_bytes());
        d[44..48].copy_from_slice(&0x109u32.to_le_bytes()); // Block64KBS

        let (parsed, canonical) = parse(&d).unwrap();
        assert_eq!(canonical, 0x109);
        assert_eq!(parsed.total_bytes, 65536);
        assert_eq!(parsed.alignment, 65536);
        assert_eq!(parsed.pitch, 256);
        assert_eq!(parsed.texel(0, 0, 0, 1, 0, 0), Some(16));
        assert_eq!(parsed.texel(0, 0, 16, 0, 0, 0), Some(512));
        assert_eq!(parsed.texel(0, 0, 255, 127, 0, 0), Some(49151));
        assert_eq!(compute_surface_allocation(&d), Some((65536, 65536)));

        // Unknown 0x300000 flag must remain explicitly rejected.
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
        // Known D3D12 usage flag (ALLOW_RENDER_TARGET = 0x1) is admitted.
        d[48..52].copy_from_slice(&0x1u32.to_le_bytes());
        assert!(parse(&d).is_ok());
    }
    #[test]
    fn wave34_texel() {
        let (l, _) = parse(&desc()).unwrap();
        assert_eq!(l.texel(0, 0, 64, 0, 0, 0), Some(256));
        assert_eq!(l.texel(0, 0, 65, 0, 0, 0), None);
        assert_eq!(l.texel(0, 0, 0, 1, 0, 0), None);
    }
    #[test]
    fn wave34_layout() {
        let (l, _) = parse(&desc()).unwrap();
        let b = l.layout();
        assert_eq!(b.len(), 0x1b40);
        assert_eq!(u64::from_le_bytes(b[..8].try_into().unwrap()), 512);
        assert_eq!(u32::from_le_bytes(b[0x1b38..0x1b3c].try_into().unwrap()), 2);
    }
    #[test]
    fn wave34_ranges() {
        assert!(disjoint(10, 10, 20, 8));
        assert!(!disjoint(10, 10, 19, 8));
        assert!(!disjoint(u64::MAX, 1, 0, 1));
    }
    #[test]
    fn alloc2_display_modes_allocate_like_standard_geometry() {
        // Layout words 0x102/0x106/0x10A are 0x100 | modes 2/6/10
        // (SW_256B_D/SW_4KB_D/SW_64KB_D): same block sizes as standard
        // modes 1/5/9, so allocation totals match the standard geometry.
        // Expected bytes are the R8 256x128 witness literals already used
        // for the standard modes above.
        fn desc2d(w: u64, h: u32, fmt: u32, layout: u32, layers: u16, mips: u16) -> [u8; 56] {
            let mut d = [0u8; 56];
            d[0..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
            d[16..24].copy_from_slice(&w.to_le_bytes());
            d[24..28].copy_from_slice(&h.to_le_bytes());
            d[28..30].copy_from_slice(&layers.to_le_bytes());
            d[30..32].copy_from_slice(&mips.to_le_bytes());
            d[32..36].copy_from_slice(&fmt.to_le_bytes());
            d[36..40].copy_from_slice(&1u32.to_le_bytes()); // samples
            d[44..48].copy_from_slice(&layout.to_le_bytes());
            d
        }
        for (display, standard, bytes, alignment) in [
            (0x102u32, 0x101u32, 32768u64, 256u64),
            (0x106, 0x105, 32768, 4096),
            (0x10a, 0x109, 65536, 65536),
        ] {
            let d = desc2d(256, 128, 61, display, 1, 1);
            assert_eq!(
                compute_surface_allocation(&d),
                Some((bytes, alignment)),
                "layout {display:#x}"
            );
            assert_eq!(
                compute_surface_allocation(&d),
                compute_surface_allocation(&desc2d(256, 128, 61, standard, 1, 1))
            );
            // Allocation metadata only: the texture-computer parse path
            // (texel offsets, layout serialization) still rejects the
            // display words.
            assert_eq!(parse(&d), Err(UNSUPPORTED), "layout {display:#x}");
        }
        // Mip chain and array layers follow the standard 4 KiB geometry:
        // RGBA8 64x64, mip1 32x32, 2 layers -> (4 + 1 tiles) * 4096 * 2.
        let chain = desc2d(64, 64, 28, 0x106, 2, 2);
        assert_eq!(compute_surface_allocation(&chain), Some((40960, 4096)));
        let mut aligned = chain;
        aligned[8..16].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(compute_surface_allocation(&aligned), Some((40960, 4096)));
        let mut misaligned = chain;
        misaligned[8..16].copy_from_slice(&256u64.to_le_bytes());
        assert_eq!(compute_surface_allocation(&misaligned), None);
        // Bounds inherited from the standard path stay in force.
        for (offset, value) in [(0usize, 2u32), (0, 4), (36, 2), (48, 0x300000), (32, 71)] {
            let mut bad = chain;
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                compute_surface_allocation(&bad),
                None,
                "offset {offset} value {value:#x}"
            );
        }
        // Unmodeled mode numbers in 0x100..=0x111 stay rejected.
        for layout in [
            0x103u32, 0x107, 0x108, 0x10b, 0x10c, 0x10d, 0x10e, 0x10f, 0x110, 0x111,
        ] {
            assert_eq!(
                compute_surface_allocation(&desc2d(64, 64, 28, layout, 1, 1)),
                None,
                "layout {layout:#x}"
            );
        }
    }
}

#[cfg(test)]
mod phoenix_v7_copy_tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions};
    #[test]
    fn phoenix_v7_uint_copy_roundtrip() {
        let mut d = [0u8; 56];
        for (o, v) in [
            (0, 3u32),
            (16, 1),
            (24, 1),
            (28, 0x10001),
            (32, 30),
            (36, 1),
            (48, 0x300000),
        ] {
            d[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(phoenix_v4_surface_mode(&d), Some(0x105));
        let (layout, _) = parse_with_policy(&d, true).unwrap();
        let mut m = GuestMemory::new();
        for base in [0x40000, 0x50000, 0x60000] {
            m.map_region(base, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        m.write_bytes(0x50000, &[7, 8, 9, 10]).unwrap();
        phoenix_v7_copy_surface(layout, &mut m, 0x40000, 0x50000, 0, 0, 4, 4, true).unwrap();
        phoenix_v7_copy_surface(layout, &mut m, 0x40000, 0x60000, 0, 0, 4, 4, false).unwrap();
        let mut out = [0u8; 4];
        m.read_bytes(0x60000, &mut out).unwrap();
        assert_eq!(out, [7, 8, 9, 10]);
        assert!(
            phoenix_v7_copy_surface(layout, &mut m, 0x40000, 0x50000, 0, 0, 3, 4, true).is_err()
        );
        assert!(
            phoenix_v7_copy_surface(layout, &mut m, 0x40000, 0x40000, 0, 0, 4, 4, true).is_err()
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v9_scalar_texture_layouts() {
    // PHOENIX_NATIVE_BATCH_V9: layout byte size is independent of shader
    // interpretation. Preserve the original exact-shape experimental gate.
    for format in [28u32, 29, 30, 41, 42, 43, 87, 91] {
        let mut d = [0u8; 56];
        for (o, v) in [
            (0, 3u32),
            (16, 1),
            (24, 1),
            (28, 0x10001),
            (32, format),
            (36, 1),
            (48, 0x300000),
        ] {
            d[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(phoenix_v4_surface_mode(&d), Some(0x105));
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((4096, 4096)));
        assert!(parse(&d).is_err());
    }
}

#[cfg(test)]
#[test]
fn phoenix_v10_singleton_volume_roundtrip() {
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 4u32),
        (16, 1),
        (24, 1),
        (28, 0x10001),
        (32, 28),
        (36, 1),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(phoenix_v4_surface_mode(&d), Some(0x105));
    let (l, mode) = parse_with_policy(&d, true).unwrap();
    assert_eq!(mode, 0x105);
    assert_eq!(l.dim, 4);
    assert_eq!((l.total_bytes, l.alignment), (4096, 4096));
    assert_eq!(l.texel(0, 0, 0, 0, 0, 0), Some(0));
    assert_eq!(l.texel(0, 0, 0, 0, 1, 0), None);
    assert_eq!(l.texel(0, 0, 1, 0, 0, 0), None);
    assert_eq!(
        u32::from_le_bytes(l.layout()[0x1b38..0x1b3c].try_into().unwrap()),
        4
    );
    assert!(parse(&d).is_err());
    let mut m = crate::memory::GuestMemory::new();
    for base in [0x40000, 0x50000, 0x60000] {
        m.map_region(base, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
    }
    m.write_bytes(0x50000, &[11, 22, 33, 44]).unwrap();
    phoenix_v7_copy_surface(l, &mut m, 0x40000, 0x50000, 0, 0, 4, 4, true).unwrap();
    phoenix_v7_copy_surface(l, &mut m, 0x40000, 0x60000, 0, 0, 4, 4, false).unwrap();
    let mut out = [0u8; 4];
    m.read_bytes(0x60000, &mut out).unwrap();
    assert_eq!(out, [11, 22, 33, 44]);
    d[28..30].copy_from_slice(&2u16.to_le_bytes());
    assert!(parse_with_policy(&d, true).is_err());
}

#[cfg(test)]
mod phoenix_v19_cube_tests {
    use super::*;
    use crate::memory::{GuestMemory, MemoryPermissions};
    fn cube() -> [u8; 56] {
        let mut d = [0u8; 56];
        for (o, v) in [
            (0, 3u32),
            (16, 1),
            (24, 1),
            (28, 0x10006),
            (32, 28),
            (36, 1),
            (48, 0x300000),
        ] {
            d[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        d
    }
    #[test]
    fn phoenix_v19_cube_layout_and_allocation() {
        let mut d = cube();
        assert_eq!(phoenix_v4_surface_mode(&d), Some(0x105));
        assert!(parse(&d).is_err());
        let (l, mode) = parse_with_policy(&d, true).unwrap();
        assert_eq!(mode, 0x105);
        assert_eq!(
            (l.layers, l.mips, l.layer_bytes, l.total_bytes, l.alignment),
            (6, 1, 4096, 24576, 4096)
        );
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((24576, 4096)));
        for i in 0..6 {
            assert_eq!(l.texel(0, 0, 0, 0, i, 0), Some(i * 4096));
        }
        assert_eq!(l.texel(0, 0, 0, 0, 6, 0), None);
        assert_eq!(l.texel(0, 1, 0, 0, 0, 0), None);
        let meta = l.layout();
        assert_eq!(u64::from_le_bytes(meta[..8].try_into().unwrap()), 24576);
        assert_eq!(
            u64::from_le_bytes(meta[0x60..0x68].try_into().unwrap()),
            4096
        );
        d[8..16].copy_from_slice(&4096u64.to_le_bytes());
        d[44..48].copy_from_slice(&0x105u32.to_le_bytes());
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((24576, 4096)));
        for (o, v) in [
            (28, 0x10005u32),
            (32, 41),
            (36, 4),
            (40, 1),
            (44, 0x109),
            (48, 0x700000),
        ] {
            let mut bad = d;
            bad[o..o + 4].copy_from_slice(&v.to_le_bytes());
            assert!(phoenix_v19_cube_mode(&bad).is_none());
        }
    }
    #[test]
    fn phoenix_v19_cube_copy_roundtrip() {
        let (l, _) = parse_with_policy(&cube(), true).unwrap();
        let mut m = GuestMemory::new();
        m.wave48_configure_gpu_va(4).unwrap();
        let base = m.wave49_commit_gpu_va(0x200000).unwrap();
        m.map_region(0x50000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.map_region(0x60000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        for i in 0..6u64 {
            let p = [i as u8 + 1, 0x42, 0x88, 0xff];
            m.write_bytes(0x50000, &p).unwrap();
            phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, i, 4, 4, true).unwrap();
        }
        for i in 0..6u64 {
            phoenix_v7_copy_surface(l, &mut m, base, 0x60000, 0, i, 4, 4, false).unwrap();
            let mut p = [0u8; 4];
            m.read_bytes(0x60000, &mut p).unwrap();
            assert_eq!(p, [i as u8 + 1, 0x42, 0x88, 0xff]);
            let mut direct = [0u8; 4];
            m.read_bytes(base + i * 4096, &mut direct).unwrap();
            assert_eq!(direct, p);
        }
        let faces = phoenix_v19_cube_faces(&m, base).unwrap();
        for (i, p) in faces.iter().enumerate() {
            assert_eq!(*p, [i as u8 + 1, 0x42, 0x88, 0xff]);
        }
        assert!(phoenix_v19_cube_faces(&m, base + 1).is_err());
        assert!(phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 6, 4, 4, true).is_err());
        assert!(phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 0, 3, 4, true).is_err());
    }
}

// PHOENIX_FIRST_LIGHT_V19

#[cfg(test)]
#[test]
fn phoenix_v20_two_cube_layout_copy() {
    use crate::memory::{GuestMemory, MemoryPermissions};
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 1),
        (24, 1),
        (28, 0x1000c),
        (32, 28),
        (36, 1),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    let (l, mode) = parse_with_policy(&d, true).unwrap();
    assert_eq!(mode, 0x105);
    assert_eq!(
        (l.layers, l.layer_bytes, l.total_bytes, l.alignment),
        (12, 4096, 49152, 4096)
    );
    assert_eq!(phoenix_v4_surface_allocation(&d), Some((49152, 4096)));
    assert!(parse(&d).is_err());
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    m.map_region(0x50000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x60000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    for i in 0..12u64 {
        assert_eq!(l.texel(0, 0, 0, 0, i, 0), Some(i * 4096));
        m.write_bytes(0x50000, &[i as u8 + 1, 0x42, 0x88, 0xff])
            .unwrap();
        phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, i, 4, 4, true).unwrap();
    }
    for i in 0..12u64 {
        phoenix_v7_copy_surface(l, &mut m, base, 0x60000, 0, i, 4, 4, false).unwrap();
        let mut b = [0; 4];
        m.read_bytes(0x60000, &mut b).unwrap();
        assert_eq!(b, [i as u8 + 1, 0x42, 0x88, 0xff]);
    }
    assert!(l.texel(0, 0, 0, 0, 12, 0).is_none());
    assert!(phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 12, 4, 4, true).is_err());
    for layers in [0u16, 65, 2048] {
        let mut bad = d;
        bad[28..30].copy_from_slice(&layers.to_le_bytes());
        assert!(parse_with_policy(&bad, true).is_err());
    }
}

// PHOENIX_FIRST_LIGHT_V20

#[cfg(test)]
#[test]
fn phoenix_v21_singleton_array_copy() {
    use crate::memory::{GuestMemory, MemoryPermissions};
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 1),
        (24, 1),
        (28, 0x10002),
        (32, 28),
        (36, 1),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    m.map_region(0x50000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x60000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    for n in [2u16, 3, 4, 5, 6, 7, 12, 13, 32, 64] {
        d[28..30].copy_from_slice(&n.to_le_bytes());
        let (l, mode) = parse_with_policy(&d, true).unwrap();
        assert_eq!(mode, 0x105);
        assert_eq!(l.total_bytes, u64::from(n) * 4096);
        assert_eq!(l.layer_bytes, 4096);
        assert!(parse(&d).is_err());
        for i in 0..u64::from(n) {
            let value = [i as u8, 0x42, 0x88, 0xff];
            m.write_bytes(0x50000, &value).unwrap();
            phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, i, 4, 4, true).unwrap();
        }
        for i in 0..u64::from(n) {
            phoenix_v7_copy_surface(l, &mut m, base, 0x60000, 0, i, 4, 4, false).unwrap();
            let mut out = [0; 4];
            m.read_bytes(0x60000, &mut out).unwrap();
            assert_eq!(out, [i as u8, 0x42, 0x88, 0xff]);
        }
        assert!(l.texel(0, 0, 0, 0, u64::from(n), 0).is_none());
    }
    for n in [0u16, 65, 2048] {
        d[28..30].copy_from_slice(&n.to_le_bytes());
        assert!(parse_with_policy(&d, true).is_err());
    }
}

// PHOENIX_FIRST_LIGHT_V21

#[cfg(test)]
#[test]
fn phoenix_v22_srgb_1d_roundtrip() {
    use crate::memory::{GuestMemory, MemoryPermissions};
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 2u32),
        (16, 256),
        (24, 1),
        (28, 0x10001),
        (32, 29),
        (36, 1),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert!(parse(&d).is_err());
    let (l, mode) = parse_with_policy(&d, true).unwrap();
    assert_eq!(
        (mode, l.pitch, l.total_bytes, l.alignment),
        (0x100, 1024, 65536, 65536)
    );
    assert_eq!(l.texel(0, 0, 255, 0, 0, 0), Some(1020));
    assert!(l.texel(0, 0, 256, 0, 0, 0).is_none());
    assert!(l.texel(0, 0, 0, 1, 0, 0).is_none());
    for align in [0u64, 4096, 65536] {
        d[8..16].copy_from_slice(&align.to_le_bytes());
        assert_eq!(phoenix_v4_surface_allocation(&d), Some((65536, 65536)));
    }
    d[44..48].copy_from_slice(&0x100u32.to_le_bytes());
    assert_eq!(phoenix_v4_surface_allocation(&d), Some((65536, 65536)));
    let mut m = GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let base = m.wave49_commit_gpu_va(0x200000).unwrap();
    m.map_region(0x50000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    m.map_region(0x60000, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    let input: Vec<u8> = (0..1024).map(|i| ((i * 17 + 13) % 251) as u8).collect();
    m.write_bytes(0x50000, &input).unwrap();
    m.write_bytes(base + 1024, &[0x5a; 16]).unwrap();
    phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 0, 1024, 1024, true).unwrap();
    phoenix_v7_copy_surface(l, &mut m, base, 0x60000, 0, 0, 1024, 1024, false).unwrap();
    let mut out = vec![0; 1024];
    m.read_bytes(0x60000, &mut out).unwrap();
    assert_eq!(out, input);
    let mut pad = [0; 16];
    m.read_bytes(base + 1024, &mut pad).unwrap();
    assert_eq!(pad, [0x5a; 16]);
    assert!(phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 1, 1024, 1024, true).is_err());
    assert!(phoenix_v7_copy_surface(l, &mut m, base, 0x50000, 0, 0, 1023, 1024, true).is_err());
    for (o, v) in [(24, 2u32), (28, 0x20001), (32, 28), (36, 4), (44, 0x105)] {
        let mut bad = d;
        bad[o..o + 4].copy_from_slice(&v.to_le_bytes());
        assert!(phoenix_v22_1d_mode(&bad).is_none());
    }
}

// PHOENIX_FIRST_LIGHT_V22

// PHOENIX_V36: the observed startup path asks for a 2D texture whose console
// resource flags have no verified meaning. The experimental policy suggests
// explicit linear and the texture computer accepts it; the default policy
// still rejects the unknown flags.
#[cfg(test)]
#[test]
fn phoenix_v36_console_2d_linear_suggestion() {
    let mut d = [0u8; 56];
    for (o, v) in [
        (0u32, 2u32),
        (16, 256),
        (24, 1),
        (32, 29),
        (36, 1),
        (48, 0x300000),
    ] {
        d[o as usize..o as usize + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    assert!(
        parse(&d).is_err(),
        "unknown console flags stay rejected by default"
    );
    let (layout, mode) = parse_with_policy(&d, true).unwrap();
    assert_eq!(mode, 0x100);
    assert_eq!(layout.pitch, 1024);
    assert_eq!(layout.texel(0, 0, 255, 0, 0, 0), Some(1020));
    assert!(layout.texel(0, 0, 0, 1, 0, 0).is_none());
    // The suggested layout is accepted when the guest passes it back.
    d[44..48].copy_from_slice(&0x100u32.to_le_bytes());
    assert!(parse_with_policy(&d, true).is_ok());
    // Dimension 3 (TEXTURE2D) is admitted under the same policy since
    // wave-34 measured guest 2D shapes; a volume (dimension 4) never
    // reaches this 2D policy.
    d[0..4].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(phoenix_v36_linear_2d_mode(&d), Some(0x100));
    d[0..4].copy_from_slice(&4u32.to_le_bytes());
    assert!(phoenix_v36_linear_2d_mode(&d).is_none());
    // A nonzero sample count or unknown flags on another dimension stay out.
    d[0..4].copy_from_slice(&2u32.to_le_bytes());
    d[44..48].copy_from_slice(&0u32.to_le_bytes());
    d[48..52].copy_from_slice(&0x100000u32.to_le_bytes());
    assert!(phoenix_v36_linear_2d_mode(&d).is_none());
}
