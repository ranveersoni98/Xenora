// SPDX-License-Identifier: GPL-3.0-or-later
use xenora_shader::{
    Architecture::Gfx1030,
    GraphicsAbi, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT,
    air::graphics::{Error, Target, probe},
};

const VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");
const PS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-ps.bin");
// Test inputs to the compiler gate only. No Metal capability is inferred.
const TARGET: Target = Target {
    apple_family: 7,
    graphics_readback_passed: true,
};

#[test]
fn graphics_requires_its_own_probe() {
    for target in [
        Target {
            graphics_readback_passed: false,
            ..TARGET
        },
        Target {
            apple_family: 6,
            ..TARGET
        },
    ] {
        assert!(matches!(
            target.compile(Gfx1030, VS, PS),
            Err(Error::UnprobedTarget)
        ));
    }
}

#[test]
fn probe_contains_distinct_vertex_and_fragment_libraries() {
    let pair = probe().unwrap();
    assert_eq!(
        pair.cache_key(),
        TARGET.compile(Gfx1030, VS, PS).unwrap().cache_key()
    );
    for (kind, (bytes, entry)) in pair
        .libraries()
        .into_iter()
        .zip([VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT])
        .enumerate()
    {
        assert_eq!(&bytes[..8], b"MTLB\x01\x80\x02\x00");
        assert_eq!(&bytes[8..10], &[8, 0]);
        assert_eq!(
            u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            bytes.len() as u64
        );
        assert_eq!(&bytes[96..100], b"NAME");
        assert_eq!(&bytes[102..102 + entry.len()], entry.as_bytes());
        let tag = 103 + entry.len();
        assert_eq!(&bytes[tag..tag + 6], b"TYPE\x01\x00");
        assert_eq!(bytes[tag + 6], kind as u8);
        let payload = u64::from_le_bytes(bytes[72..80].try_into().unwrap()) as usize;
        assert_eq!(&bytes[payload + 20..payload + 24], b"BC\xc0\xde");
    }
}

#[test]
fn binding_and_stage_changes_partition_the_cache() {
    let original = probe().unwrap();
    let newer = Target {
        apple_family: 10,
        ..TARGET
    }
    .compile(Gfx1030, VS, PS)
    .unwrap();
    assert_ne!(original.cache_key(), newer.cache_key());
    let mut abi = GraphicsAbi::synthetic();
    abi.vertex_buffers[1].slot = 5;
    abi.vertex_attributes[1].buffer = 5;
    let rebound = TARGET
        .compile_with_stage_abi(Gfx1030, VS, PS, &abi, &abi, None)
        .unwrap();
    assert_ne!(original.cache_key(), rebound.cache_key());
    assert_eq!(original.libraries()[1], rebound.libraries()[1]);
    let constant = TARGET
        .compile(
            Gfx1030,
            VS,
            include_bytes!("../../../fixtures/rdna2/x9-constant-ps.bin"),
        )
        .unwrap();
    assert_ne!(original.cache_key(), constant.cache_key());
    assert_eq!(original.libraries()[0], constant.libraries()[0]);
}

#[test]
fn unsupported_pixel_math_fails_instead_of_substituting_msl() {
    let ps = include_bytes!("../../../fixtures/rdna2/x9-f16-alu-ps.bin");
    assert!(matches!(
        TARGET.compile(Gfx1030, VS, ps),
        Err(Error::Unsupported { stage: "pixel", .. })
    ));
}
