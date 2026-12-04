// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::{DepthCompareProbe, MetalDepth32Texture};
use xenora_texture::compare::sample_depth_comparison;
use xenora_texture::{AddressMode, FilterMode, SamplerCompareFunction, SamplerDesc};

use super::{context, native};

const DEPTHS: [f32; 2] = [0.25, 0.75];

fn depth(x: usize, _y: usize) -> f32 {
    DEPTHS[x]
}

fn compare_desc(filter: FilterMode, compare: SamplerCompareFunction) -> SamplerDesc {
    SamplerDesc {
        min_filter: filter,
        mag_filter: filter,
        ..SamplerDesc::nearest_clamp().with_compare(compare)
    }
}

fn probes() -> [DepthCompareProbe; 3] {
    [
        DepthCompareProbe {
            uv: [0.25, 0.5],
            reference: 0.5,
        },
        DepthCompareProbe {
            uv: [0.5, 0.5],
            reference: 0.5,
        },
        DepthCompareProbe {
            uv: [0.75, 0.5],
            reference: 0.5,
        },
    ]
}

#[test]
fn depth_compare_matches_independent_reference_before_filtering() {
    let metal = context();
    let texture = native(MetalDepth32Texture::upload(metal.device(), 2, 1, &DEPTHS));
    assert_eq!(texture.extent(), (2, 1));
    let probes = probes();

    for filter in [FilterMode::Nearest, FilterMode::Linear] {
        let desc = compare_desc(filter, SamplerCompareFunction::Less);
        let actual = native(metal.probe_depth32_compare(&texture, &desc, &probes));
        let expected: Vec<f32> = probes
            .iter()
            .map(|probe| {
                sample_depth_comparison(
                    2,
                    1,
                    depth,
                    &desc,
                    probe.uv[0],
                    probe.uv[1],
                    probe.reference,
                )
                .expect("valid software comparison probe")
            })
            .collect();
        assert_eq!(actual, expected, "{filter:?}");
    }

    // Program and validate every comparison function. Expectations are again
    // derived by the independent software implementation rather than by the
    // native encoder under test.
    for compare in [
        SamplerCompareFunction::Never,
        SamplerCompareFunction::Less,
        SamplerCompareFunction::Equal,
        SamplerCompareFunction::LessEqual,
        SamplerCompareFunction::Greater,
        SamplerCompareFunction::NotEqual,
        SamplerCompareFunction::GreaterEqual,
        SamplerCompareFunction::Always,
    ] {
        let desc = compare_desc(FilterMode::Nearest, compare);
        let actual = native(metal.probe_depth32_compare(&texture, &desc, &probes));
        let expected: Vec<f32> = probes
            .iter()
            .map(|probe| {
                sample_depth_comparison(
                    2,
                    1,
                    depth,
                    &desc,
                    probe.uv[0],
                    probe.uv[1],
                    probe.reference,
                )
                .expect("valid software comparison probe")
            })
            .collect();
        assert_eq!(actual, expected, "{compare:?}");
    }
}

#[test]
fn depth_compare_validation_rejects_invalid_inputs_before_encoding() {
    let metal = context();
    assert!(MetalDepth32Texture::allocate(metal.device(), 0, 1).is_err());
    assert!(MetalDepth32Texture::upload(metal.device(), 2, 1, &[0.5]).is_err());
    assert!(MetalDepth32Texture::upload(metal.device(), 2, 1, &[0.5, f32::NAN]).is_err());
    assert!(MetalDepth32Texture::upload(metal.device(), 2, 1, &[0.5, 1.5]).is_err());

    let texture = native(MetalDepth32Texture::upload(metal.device(), 2, 1, &DEPTHS));
    let probes = probes();
    assert!(
        metal
            .probe_depth32_compare(&texture, &SamplerDesc::nearest_clamp(), &probes)
            .is_err()
    );
    let desc = compare_desc(FilterMode::Nearest, SamplerCompareFunction::Less);
    assert!(metal.probe_depth32_compare(&texture, &desc, &[]).is_err());
    let invalid = [DepthCompareProbe {
        uv: [f32::NAN, 0.5],
        reference: 0.5,
    }];
    assert!(
        metal
            .probe_depth32_compare(&texture, &desc, &invalid)
            .is_err()
    );
    let invalid = [DepthCompareProbe {
        uv: [0.5, 0.5],
        reference: 1.5,
    }];
    assert!(
        metal
            .probe_depth32_compare(&texture, &desc, &invalid)
            .is_err()
    );

    let mut border = desc;
    border.address_u = AddressMode::ClampToBorder;
    assert!(
        metal
            .probe_depth32_compare(&texture, &border, &probes)
            .is_err()
    );

    let mut ambiguous = desc;
    ambiguous.min_filter = FilterMode::Nearest;
    ambiguous.mag_filter = FilterMode::Linear;
    assert!(
        metal
            .probe_depth32_compare(&texture, &ambiguous, &probes)
            .is_err()
    );

    let mut nonzero_mip = desc;
    nonzero_mip.explicit_mip = Some(1);
    assert!(
        metal
            .probe_depth32_compare(&texture, &nonzero_mip, &probes)
            .is_err()
    );
}
