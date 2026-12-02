// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_shader::{Architecture, ENTRY_POINT, compile};

use super::context;

const IMAGE_LOAD: &[u8] = include_bytes!("../../../../fixtures/rdna2/image-load.bin");
const IMAGE_LOAD_MIP: &[u8] = include_bytes!("../../../../fixtures/rdna2/image-load-mip.bin");

fn packed_i16x2(x: i32, y: i32) -> u32 {
    u32::from(x as u16) | (u32::from(y as u16) << 16)
}

fn texel_byte(level: u32, x: usize, y: usize, channel: usize) -> u8 {
    ((level << 6) | ((y as u32) << 4) | ((x as u32) << 2) | channel as u32) as u8
}

fn texels() -> (Vec<u8>, Vec<u8>, Vec<u32>) {
    let mut mip0 = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            for channel in 0..4 {
                mip0.push(texel_byte(0, x, y, channel));
            }
        }
    }
    let mut mip1 = Vec::new();
    for y in 0..2 {
        for x in 0..2 {
            for channel in 0..4 {
                mip1.push(texel_byte(1, x, y, channel));
            }
        }
    }
    let words = mip0
        .as_chunks::<4>()
        .0
        .iter()
        .chain(mip1.as_chunks::<4>().0.iter())
        .map(|word| u32::from_le_bytes(*word))
        .collect();
    (mip0, mip1, words)
}

fn input() -> Vec<u32> {
    let mut input = vec![
        0x0000_0001, // T# base-address field 1 -> byte offset 0x100
        0xC380_0000, // min lod 0, format 56, width-1 3 high bits
        0x8000_C000, // width-1 3 low bits, height-1 3, resource level 1
        0x9001_0fac, // dst_sel RGBA, base 0, last 1, type 9 (2D)
        0,
        0,
        0,
        0,
    ];
    let cases = [
        (0, 0),
        (3, 3),
        (1, 1),
        (3, 0),
        (0, 3),
        (-1, 0),
        (4, 0),
        (0, -1),
        (0, 4),
        (-32768, 0),
        (32767, 0),
        (1, 2),
        (2, 1),
        (2, 2),
        (1, 0),
        (0, 1),
    ];
    input.extend(cases.map(|(x, y)| packed_i16x2(x, y)));
    input.resize(64, 0);
    let (_, _, words) = texels();
    input.extend(words);
    input
}

fn bound_texture() -> MetalRgba8Texture {
    let (mip0, mip1, _) = texels();
    let desc = Rgba8TextureDesc::new(4, 4, 2).expect("valid 4x4 two-level texture");
    let level0 = Rgba8MipLevel::new_packed(0, 4, 4, &mip0);
    let level1 = Rgba8MipLevel::new_packed(1, 2, 2, &mip1);
    MetalRgba8Texture::upload(context().device(), desc, &[level0, level1])
        .expect("upload RGBA8 4x4 + 2x2 texture to Metal")
}

fn expected(input: &[u32], mip: u32, component: usize) -> Vec<u32> {
    (0..input.len())
        .map(|lane| {
            let word = input.get(8 + lane).copied().unwrap_or(0);
            let x = word & 0xffff;
            let y = word >> 16;
            let extent = 4usize >> mip;
            if x as usize >= extent || y as usize >= extent {
                0
            } else {
                (f32::from(texel_byte(mip, x as usize, y as usize, component)) / 255.0).to_bits()
            }
        })
        .collect()
}

fn destinations() -> [(u8, usize); 4] {
    [(5, 0), (6, 1), (7, 2), (8, 3)]
}

fn store_destination(code: &[u8], vgpr: u8) -> Vec<u8> {
    let mut code = code.to_vec();
    let store = code.len() - 16;
    assert_eq!(code[store + 7], 0x80, "buffer_store encoding");
    code[store + 5] = vgpr;
    code
}

fn check_fixture(fixture: &[u8], mip: u32, form: &str) {
    let input = input();
    let texture = bound_texture();
    for (destination, component) in destinations() {
        let code = store_destination(fixture, destination);
        let compiled = compile(Architecture::Gfx1030, &code).expect("compile typed image load");
        assert!(compiled.ir.contains(form), "{}: {}", form, compiled.ir);
        assert!(
            compiled
                .msl
                .contains("texture2d<float, access::read> tex0 [[texture(0)]]"),
            "{}",
            compiled.msl
        );
        let wanted = expected(&input, mip, component);
        let oracle = xenora_ref::execute(&code, &input).expect("CPU reference");
        assert_eq!(oracle, wanted, "CPU destination v{destination}");
        let actual = context()
            .run_words_typed_image(&compiled.msl, ENTRY_POINT, &input, &texture)
            .expect("compiled and completed native Metal typed-image dispatch");
        assert_eq!(actual, wanted, "GPU destination v{destination}");
    }
}

#[test]
fn translated_image_load_base_level_matrix() {
    check_fixture(IMAGE_LOAD, 0, "image_load.2d.f32");
    println!(
        "device={} verified typed image_load RGBA",
        context().device_name()
    );
}

#[test]
fn translated_image_load_explicit_mip_matrix() {
    check_fixture(IMAGE_LOAD_MIP, 1, "image_load_mip.2d.f32");
    println!(
        "device={} verified typed image_load_mip RGBA",
        context().device_name()
    );
}

#[test]
fn typed_image_binding_mismatch_is_refused() {
    let input = input();
    let compiled = compile(Architecture::Gfx1030, IMAGE_LOAD).expect("compile typed image load");
    let (mip0, _, _) = texels();
    let desc = Rgba8TextureDesc::new(4, 4, 1).expect("valid one-level texture");
    let level0 = Rgba8MipLevel::new_packed(0, 4, 4, &mip0);
    let wrong = MetalRgba8Texture::upload(context().device(), desc, &[level0])
        .expect("upload mismatched one-level texture");
    let error = context()
        .run_words_typed_image(&compiled.msl, ENTRY_POINT, &input, &wrong)
        .expect_err("a one-level texture does not satisfy the two-level T#");
    assert!(
        error.to_string().contains("descriptor disagrees"),
        "{error}"
    );
}
