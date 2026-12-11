// SPDX-License-Identifier: GPL-3.0-or-later
//! Measured desktop AMD GFX10 reference; no Scarlett equivalence claimed.
use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

#[test]
fn measured_standard_tiles() {
    let mut layout = None;
    let mut key = (0, 0, 0, 0);
    let mut count = 0;
    for line in include_str!("data/addrlib_measured_standard.txt").lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let (kind, rest) = line.split_once(' ').unwrap();
        let a: Vec<usize> = rest
            .split_whitespace()
            .map(|v| v.parse().unwrap())
            .collect();
        let current = (a[0], a[1], a[2], a[3]);
        if layout.is_none() || key != current {
            key = current;
            let swizzle = match a[2] {
                1 => SwizzleMode::Micro256BS,
                5 => SwizzleMode::Block4KBS,
                9 => SwizzleMode::Block64KBS,
                _ => panic!("unexpected mode"),
            };
            layout = Some(
                TiledSurfaceLayout::new(TiledSurfaceDesc {
                    width: a[0],
                    height: a[1],
                    swizzle,
                    element: ElementLayout::from_bytes(a[3] / 8).unwrap(),
                    pipe_bank_xor: 0,
                })
                .unwrap(),
            );
        }
        let l = layout.as_ref().unwrap();
        match kind {
            "S" => {
                assert_eq!(l.tiled_byte_len(), a[4], "{line}");
                assert_eq!(l.tile_extent_elements(), (a[5], a[6]), "{line}");
            }
            "T" => {
                assert_eq!(l.element_offset(a[4], a[5]).unwrap(), a[6], "{line}");
                count += 1;
            }
            _ => panic!("unexpected vector"),
        }
    }
    assert!(count >= 1000);
}
