// SPDX-License-Identifier: GPL-3.0-or-later
//! Original linear upload layout fixture. Not an Xbox tiled resource ABI.
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
const DLL: &str = "xenora_texture_layout_fixture.dll";
const INVALID: u64 = 0x80070057;
const SMALL: u64 = 0x8007007a;
const UNSUPPORTED: u64 = 0x80004001;
const LIMIT: u64 = 64 * 1024 * 1024;
type R<T> = Result<T, u64>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Desc {
    format: u32,
    width: u32,
    height: u32,
    layers: u32,
    mips: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Foot {
    width: u64,
    height: u64,
    rows: u64,
    row_bytes: u64,
    pitch: u64,
    offset: u64,
    tight_offset: u64,
}
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    feet: Vec<Foot>,
    padded: u64,
    tight: u64,
}
fn block(format: u32) -> R<(u64, u64)> {
    // (square block side, bytes per block), single-plane formats only.
    match format {
        2 => Ok((1, 16)), // R32G32B32A32_FLOAT
        10 => Ok((1, 8)), // R16G16B16A16_FLOAT
        28 | 29 | 41 | 87 | 91 => Ok((1, 4)),
        49 | 54 | 56 => Ok((1, 2)),
        61 | 65 => Ok((1, 1)),
        71 | 72 | 80 | 81 => Ok((4, 8)),
        74 | 75 | 77 | 78 | 83 | 84 | 95 | 96 | 98 | 99 => Ok((4, 16)),
        _ => Err(UNSUPPORTED),
    }
}
fn align(n: u64, a: u64) -> R<u64> {
    n.checked_add(a - 1).map(|v| v & !(a - 1)).ok_or(INVALID)
}
fn layout(d: Desc) -> R<Layout> {
    let (side, bytes) = block(d.format)?;
    if d.width == 0
        || d.height == 0
        || d.width > 16384
        || d.height > 16384
        || d.layers == 0
        || d.layers > 256
        || d.mips == 0
        || d.mips > 32 - d.width.max(d.height).leading_zeros()
    {
        return Err(INVALID);
    }
    let count = d.layers.checked_mul(d.mips).ok_or(INVALID)?;
    if count > 2048 {
        return Err(INVALID);
    }
    let mut l = Layout {
        feet: Vec::with_capacity(count as usize),
        padded: 0,
        tight: 0,
    };
    for _ in 0..d.layers {
        for m in 0..d.mips {
            let width = u64::from((d.width >> m).max(1));
            let height = u64::from((d.height >> m).max(1));
            let rows = (height + side - 1) / side;
            let row_bytes = ((width + side - 1) / side) * bytes;
            let pitch = align(row_bytes, 256)?;
            let offset = align(l.padded, 512)?;
            let tight_offset = l.tight;
            // Fixture allocates full padded rows, including padding after the last row.
            l.padded = offset.checked_add(pitch * rows).ok_or(INVALID)?;
            l.tight = l.tight.checked_add(row_bytes * rows).ok_or(INVALID)?;
            if l.padded > LIMIT || l.tight > LIMIT {
                return Err(INVALID);
            }
            l.feet.push(Foot {
                width,
                height,
                rows,
                row_bytes,
                pitch,
                offset,
                tight_offset,
            });
        }
    }
    Ok(l)
}
fn convert(l: &Layout, src: &[u8], pack: bool) -> R<Vec<u8>> {
    let (need, out) = if pack {
        (l.tight, l.padded)
    } else {
        (l.padded, l.tight)
    };
    if src.len() as u64 != need {
        return Err(INVALID);
    }
    let mut dest = vec![0; out as usize];
    for f in &l.feet {
        for row in 0..f.rows {
            let tight = (f.tight_offset + row * f.row_bytes) as usize;
            let pad = (f.offset + row * f.pitch) as usize;
            let (a, b) = if pack { (tight, pad) } else { (pad, tight) };
            let n = f.row_bytes as usize;
            dest[b..b + n].copy_from_slice(&src[a..a + n]);
        }
    }
    Ok(dest)
}
fn span(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || n == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
fn desc(m: &GuestMemory, p: u64) -> R<Desc> {
    span(m, p, 20, "read")?;
    let v = |o| m.read_u32(p + o).map_err(|_| INVALID);
    Ok(Desc {
        format: v(0)?,
        width: v(4)?,
        height: v(8)?,
        layers: v(12)?,
        mips: v(16)?,
    })
}
fn words(m: &mut GuestMemory, p: u64, values: &[u64]) -> R<()> {
    span(m, p, values.len() * 8, "write")?;
    let b: Vec<u8> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
    m.write_bytes(p, &b).map_err(|_| INVALID)
}
fn do_convert(a: &Win64Args, m: &mut GuestMemory, pack: bool) -> R<u64> {
    let l = layout(desc(m, a.rcx)?)?;
    let (need, out) = if pack {
        (l.tight, l.padded)
    } else {
        (l.padded, l.tight)
    };
    if a.r8 != need {
        return Err(INVALID);
    }
    let cap = a.get(4, m).map_err(|_| INVALID)?;
    if cap < out {
        return Err(SMALL);
    }
    span(m, a.rdx, need as usize, "read")?;
    span(m, a.r9, out as usize, "write")?;
    let mut src = vec![0; need as usize];
    m.read_bytes(a.rdx, &mut src).map_err(|_| INVALID)?;
    let result = convert(&l, &src, pack)?;
    m.write_bytes(a.r9, &result).map_err(|_| INVALID)?;
    Ok(0)
}
pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        DLL,
        "TextureLayoutInfo",
        ServiceStatus::Implemented,
        |a, _, m| {
            let result = (|| -> R<u64> {
                let l = layout(desc(m, a.rcx)?)?;
                words(m, a.rdx, &[l.feet.len() as u64, l.tight, l.padded])?;
                Ok(0)
            })();
            Ok(result.unwrap_or_else(|e| e))
        },
    );
    registry.register_with_status(
        DLL,
        "TextureSubresourceInfo",
        ServiceStatus::Implemented,
        |a, _, m| {
            let result = (|| -> R<u64> {
                let l = layout(desc(m, a.rcx)?)?;
                let i = usize::try_from(a.rdx).map_err(|_| INVALID)?;
                let f = l.feet.get(i).ok_or(INVALID)?;
                words(
                    m,
                    a.r8,
                    &[
                        f.width,
                        f.height,
                        f.rows,
                        f.row_bytes,
                        f.pitch,
                        f.offset,
                        f.tight_offset,
                    ],
                )?;
                Ok(0)
            })();
            Ok(result.unwrap_or_else(|e| e))
        },
    );
    for (name, pack) in [("PackTexture", true), ("UnpackTexture", false)] {
        registry.register_with_status(DLL, name, ServiceStatus::Implemented, move |a, _, m| {
            Ok(do_convert(a, m, pack).unwrap_or_else(|e| e))
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn d(format: u32, width: u32, height: u32, layers: u32, mips: u32) -> Desc {
        Desc {
            format,
            width,
            height,
            layers,
            mips,
        }
    }
    #[test]
    fn wave29_rgba() {
        let l = layout(d(28, 5, 3, 1, 1)).unwrap();
        assert_eq!((l.tight, l.padded), (60, 768));
        assert_eq!(l.feet[0].row_bytes, 20);
    }
    #[test]
    fn wave29_bc1() {
        let l = layout(d(71, 5, 5, 1, 3)).unwrap();
        assert_eq!((l.tight, l.padded), (48, 1280));
        assert_eq!(l.feet[1].offset, 512);
        assert_eq!(l.feet[2].offset, 1024);
    }
    #[test]
    fn wave29_bc7() {
        let l = layout(d(98, 1, 1, 1, 1)).unwrap();
        assert_eq!((l.tight, l.padded), (16, 256));
    }
    #[test]
    fn wave29_array_order() {
        let l = layout(d(61, 4, 2, 2, 2)).unwrap();
        assert_eq!(
            l.feet.iter().map(|f| f.offset).collect::<Vec<_>>(),
            vec![0, 512, 1024, 1536]
        );
        assert_eq!(l.feet[2].tight_offset, 10);
    }
    #[test]
    fn wave29_roundtrip() {
        for f in [2, 10, 28, 49, 61, 71, 98] {
            let l = layout(d(f, 9, 7, 2, 4)).unwrap();
            let s: Vec<_> = (0..l.tight).map(|i| (i % 251) as u8).collect();
            let p = convert(&l, &s, true).unwrap();
            assert_eq!(convert(&l, &p, false).unwrap(), s);
            for x in &l.feet {
                assert_eq!(x.offset % 512, 0);
                assert_eq!(x.pitch % 256, 0);
            }
        }
    }
    #[test]
    fn wave29_padding() {
        let l = layout(d(61, 3, 2, 1, 1)).unwrap();
        let p = convert(&l, &[1, 2, 3, 4, 5, 6], true).unwrap();
        assert_eq!(&p[..3], &[1, 2, 3]);
        assert_eq!(&p[256..259], &[4, 5, 6]);
        assert!(p[3..256].iter().all(|v| *v == 0));
    }
    #[test]
    fn wave29_bounds() {
        for x in [
            d(28, 0, 1, 1, 1),
            d(28, 1, 1, 1, 2),
            d(28, 1, 1, 257, 1),
            d(28, 16385, 1, 1, 1),
            d(28, 16384, 16384, 1, 1),
        ] {
            assert_eq!(layout(x), Err(INVALID));
        }
    }
    #[test]
    fn wave29_unknown() {
        assert_eq!(layout(d(0, 1, 1, 1, 1)), Err(UNSUPPORTED));
    }
    #[test]
    fn wave29_bad_source() {
        let l = layout(d(61, 2, 2, 1, 1)).unwrap();
        assert_eq!(convert(&l, &[0; 3], true), Err(INVALID));
        assert_eq!(convert(&l, &[0; 4], false), Err(INVALID));
    }
    #[test]
    fn wave29_alignment_overflow() {
        assert_eq!(align(u64::MAX, 512), Err(INVALID));
    }
}
