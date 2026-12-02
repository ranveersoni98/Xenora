// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_shader::{Architecture, ENTRY_POINT, compile};

use super::context;

const IMAGE_GET_RESINFO: &[u8] = include_bytes!("../../../../fixtures/rdna2/image-get-resinfo.bin");

fn input() -> Vec<u32> {
    let mut input = vec![
        0x0000_0001,
        0xC380_0000,
        0x8001_C001,
        0x9001_0fac,
        0,
        0,
        0,
        0,
    ];
    input.resize(144, 0);
    let mips = [0, 1, 2, 0, 1, u32::MAX, 0, 1, 3, 0, 1, 0, 2, 1, 0, 1];
    for (lane, mip) in mips.into_iter().enumerate() {
        input[8 + lane] = mip;
    }
    input
}

fn bound_texture() -> MetalRgba8Texture {
    let level0 = vec![0; 8 * 8 * 4];
    let level1 = vec![0; 4 * 4 * 4];
    let desc = Rgba8TextureDesc::new(8, 8, 2).expect("valid 8x8 two-level texture");
    let first = Rgba8MipLevel::new_packed(0, 8, 8, &level0);
    let second = Rgba8MipLevel::new_packed(1, 4, 4, &level1);
    MetalRgba8Texture::upload(context().device(), desc, &[first, second])
        .expect("upload RGBA8 8x8 + 4x4 texture to Metal")
}

fn expected(input: &[u32], component: usize) -> Vec<u32> {
    (0..input.len())
        .map(|lane| {
            let mip = input.get(8 + lane).copied().unwrap_or(0);
            if mip >= 2 {
                return 0;
            }
            match component {
                0 => 8 >> mip,
                1 => 8 >> mip,
                2 => 1,
                3 => 2,
                _ => unreachable!(),
            }
        })
        .collect()
}

fn store_destination(code: &[u8], vgpr: u8) -> Vec<u8> {
    let mut code = code.to_vec();
    let store = code.len() - 16;
    assert_eq!(code[store + 7], 0x80, "buffer_store encoding");
    code[store + 5] = vgpr;
    code
}

#[test]
fn translated_image_get_resinfo_matches_cpu_reference() {
    let input = input();
    let texture = bound_texture();
    for (destination, component) in [(5, 0), (6, 1), (7, 2), (8, 3)] {
        let code = store_destination(IMAGE_GET_RESINFO, destination);
        let compiled =
            compile(Architecture::Gfx1030, &code).expect("compile image_get_resinfo fixture");
        assert!(
            compiled.ir.contains("image_get_resinfo.2d.u32"),
            "{}",
            compiled.ir
        );
        let wanted = expected(&input, component);
        let oracle = xenora_ref::execute(&code, &input).expect("CPU reference");
        assert_eq!(oracle, wanted, "CPU destination v{destination}");
        let actual = context()
            .run_words_typed_image(&compiled.msl, ENTRY_POINT, &input, &texture)
            .expect("compiled and completed native Metal resource-information dispatch");
        assert_eq!(actual, wanted, "GPU destination v{destination}");
    }
    println!(
        "device={} verified image_get_resinfo width height depth mip-count",
        context().device_name()
    );
}
