// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::{ArrayTextureProbe, MetalRgba8TextureArray, Rgba8ArrayLayer};

use super::{context, native};

const LAYER0: [u8; 8] = [10, 0, 0, 255, 20, 0, 0, 255];
const LAYER1: [u8; 8] = [110, 0, 0, 255, 120, 0, 0, 255];
const LAYER2: [u8; 8] = [210, 0, 0, 255, 220, 0, 0, 255];

fn upload(
    device: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>,
) -> MetalRgba8TextureArray {
    native(MetalRgba8TextureArray::upload(
        device,
        2,
        1,
        3,
        &[
            Rgba8ArrayLayer::new_packed(0, 2, &LAYER0),
            Rgba8ArrayLayer::new_packed(1, 2, &LAYER1),
            Rgba8ArrayLayer::new_packed(2, 2, &LAYER2),
        ],
    ))
}

#[test]
fn texture_array_sampling_selects_exact_layers_and_texels() {
    let metal = context();
    let texture = upload(metal.device());
    assert_eq!(texture.extent(), (2, 1, 3));
    let probes = [
        ArrayTextureProbe {
            uv: [0.25, 0.5],
            layer: 0,
        },
        ArrayTextureProbe {
            uv: [0.75, 0.5],
            layer: 0,
        },
        ArrayTextureProbe {
            uv: [0.25, 0.5],
            layer: 1,
        },
        ArrayTextureProbe {
            uv: [0.75, 0.5],
            layer: 1,
        },
        ArrayTextureProbe {
            uv: [0.25, 0.5],
            layer: 2,
        },
        ArrayTextureProbe {
            uv: [0.75, 0.5],
            layer: 2,
        },
    ];
    assert_eq!(
        native(metal.probe_rgba8_texture_array(&texture, &probes)),
        [
            [10, 0, 0, 255],
            [20, 0, 0, 255],
            [110, 0, 0, 255],
            [120, 0, 0, 255],
            [210, 0, 0, 255],
            [220, 0, 0, 255],
        ]
    );
}

#[test]
fn texture_array_validation_rejects_invalid_inputs_before_encoding() {
    let metal = context();
    assert!(MetalRgba8TextureArray::allocate(metal.device(), 0, 1, 1).is_err());
    assert!(MetalRgba8TextureArray::allocate(metal.device(), 1, 1, 0).is_err());
    assert!(
        MetalRgba8TextureArray::upload(
            metal.device(),
            2,
            1,
            3,
            &[Rgba8ArrayLayer::new_packed(0, 2, &LAYER0),]
        )
        .is_err()
    );
    assert!(
        MetalRgba8TextureArray::upload(
            metal.device(),
            2,
            1,
            2,
            &[
                Rgba8ArrayLayer::new_packed(0, 2, &LAYER0),
                Rgba8ArrayLayer::new_packed(0, 2, &LAYER1),
            ]
        )
        .is_err()
    );
    assert!(
        MetalRgba8TextureArray::upload(
            metal.device(),
            2,
            1,
            2,
            &[
                Rgba8ArrayLayer::new_packed(0, 2, &LAYER0),
                Rgba8ArrayLayer::new_packed(2, 2, &LAYER1),
            ]
        )
        .is_err()
    );
    assert!(
        MetalRgba8TextureArray::upload(
            metal.device(),
            2,
            1,
            1,
            &[Rgba8ArrayLayer::new_packed(0, 2, &LAYER0[..4]),]
        )
        .is_err()
    );

    let texture = upload(metal.device());
    let valid = [ArrayTextureProbe {
        uv: [0.25, 0.5],
        layer: 0,
    }];
    assert!(metal.probe_rgba8_texture_array(&texture, &[]).is_err());
    let invalid = [ArrayTextureProbe {
        uv: [f32::NAN, 0.5],
        layer: 0,
    }];
    assert!(metal.probe_rgba8_texture_array(&texture, &invalid).is_err());
    let invalid = [ArrayTextureProbe {
        uv: [0.25, 0.5],
        layer: 3,
    }];
    assert!(metal.probe_rgba8_texture_array(&texture, &invalid).is_err());
    assert!(native(metal.probe_rgba8_texture_array(&texture, &valid))[0][0] == 10);
}
