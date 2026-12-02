// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};
use xenora_shader::{Architecture, ENTRY_POINT, compile};

use super::context;

const IMAGE_STORE: &[u8] = include_bytes!("../../../../fixtures/rdna2/image-store.bin");
const IMAGE_STORE_MIP: &[u8] = include_bytes!("../../../../fixtures/rdna2/image-store-mip.bin");
const IMAGE_STORE_DMASK5: &[u8] =
    include_bytes!("../../../../fixtures/rdna2/image-store-dmask5.bin");

fn packed_i16x2(x: i32, y: i32) -> u32 {
    u32::from(x as u16) | (u32::from(y as u16) << 16)
}

fn active_lanes(words: usize) -> Vec<usize> {
    (0..words).filter(|lane| lane % 32 < 2).collect()
}

fn store_input(mip: bool) -> Vec<u32> {
    let mut input = vec![
        0x0000_0001,
        0xC380_0000,
        0x8001_C001,
        if mip { 0x9001_0fac } else { 0x9000_0fac },
        0,
        0,
        0,
        0,
    ];
    input.resize(if mip { 144 } else { 128 }, 0);
    if mip {
        for (index, lane) in active_lanes(input.len()).into_iter().enumerate() {
            input[8 + lane] = packed_i16x2((index % 4) as i32, (index / 4) as i32);
        }
    } else {
        let coords = [
            (0, 0),
            (3, 5),
            (6, 2),
            (1, 7),
            (4, 4),
            (7, 1),
            (2, 6),
            (5, 3),
        ];
        for (index, lane) in active_lanes(input.len()).into_iter().enumerate() {
            let (x, y) = coords[index];
            input[8 + lane] = packed_i16x2(x, y);
        }
    }
    input
}

fn dmask5_input() -> Vec<u32> {
    let mut input = vec![
        0x0000_0001,
        0xC380_0000,
        0x8001_C001,
        0x9000_0fac,
        0,
        0,
        0,
        0,
    ];
    input.resize(128, 0);
    for (index, word) in input[64..128].iter_mut().enumerate() {
        let base = index as u8;
        *word = u32::from_le_bytes([
            0x30u8.wrapping_add(base),
            0x40u8.wrapping_add(base),
            0x50u8.wrapping_add(base),
            0x60u8.wrapping_add(base),
        ]);
    }
    let coords = [
        (0, 0),
        (3, 5),
        (6, 2),
        (1, 7),
        (4, 4),
        (7, 1),
        (2, 6),
        (5, 3),
    ];
    for (index, lane) in active_lanes(input.len()).into_iter().enumerate() {
        let (x, y) = coords[index];
        input[8 + lane] = packed_i16x2(x, y);
    }
    input
}

fn texture_bytes(input: &[u32], mip: bool) -> (Vec<u8>, Option<Vec<u8>>) {
    let words = |range: std::ops::Range<usize>| {
        input[range]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<u8>>()
    };
    if mip {
        (words(64..128), Some(words(128..144)))
    } else {
        (words(64..128), None)
    }
}

fn upload(input: &[u32], mip: bool) -> MetalRgba8Texture {
    let (level0, level1) = texture_bytes(input, mip);
    let desc = Rgba8TextureDesc::new(8, 8, if mip { 2 } else { 1 })
        .expect("valid typed-store texture descriptor");
    let first = Rgba8MipLevel::new_packed(0, 8, 8, &level0);
    if let Some(level1) = level1.as_deref() {
        let second = Rgba8MipLevel::new_packed(1, 4, 4, level1);
        MetalRgba8Texture::upload(context().device(), desc, &[first, second])
            .expect("upload two-level typed-store texture")
    } else {
        MetalRgba8Texture::upload(context().device(), desc, &[first])
            .expect("upload one-level typed-store texture")
    }
}

fn expected_output(input: &[u32], component: usize) -> Vec<u32> {
    (0..input.len())
        .map(|lane| {
            if lane % 32 >= 2 {
                return 0;
            }
            let byte = match component {
                0 => lane as u8 + 1,
                1 => 128,
                2 => 64,
                3 => 255,
                _ => unreachable!(),
            };
            (f32::from(byte) / 255.0).to_bits()
        })
        .collect()
}

fn expected_texture(input: &[u32], mip: bool, level: u32) -> Vec<u8> {
    let (level0, level1) = texture_bytes(input, mip);
    let mut bytes = if level == 0 {
        level0
    } else {
        level1.expect("mip fixture has level one")
    };
    let width = if level == 0 { 8 } else { 4 };
    for lane in active_lanes(input.len()) {
        let word = input[8 + lane];
        let x = (word & 0xffff) as usize;
        let y = (word >> 16) as usize;
        if level != u32::from(mip) {
            continue;
        }
        let texel = (y * width + x) * 4;
        bytes[texel..texel + 4].copy_from_slice(&[(lane + 1) as u8, 128, 64, 255]);
    }
    bytes
}

fn store_destination(code: &[u8], vgpr: u8) -> Vec<u8> {
    let mut code = code.to_vec();
    let store = code.len() - 16;
    assert_eq!(code[store + 7], 0x80, "buffer_store encoding");
    code[store + 5] = vgpr;
    code
}

fn check_fixture(fixture: &[u8], mip: bool, form: &str) {
    let input = store_input(mip);
    let texture = upload(&input, mip);
    for (vgpr, component) in [(12, 0), (13, 1), (14, 2), (15, 3)] {
        let code = store_destination(fixture, vgpr);
        let compiled = compile(Architecture::Gfx1030, &code).expect("compile typed image store");
        assert!(compiled.ir.contains(form), "{}: {}", form, compiled.ir);
        assert!(
            compiled
                .msl
                .contains("texture2d<float, access::read_write> tex0 [[texture(0)]]"),
            "{}",
            compiled.msl
        );
        assert!(
            compiled.msl.contains("xenora_store_unorm8"),
            "{}",
            compiled.msl
        );
        let wanted = expected_output(&input, component);
        let oracle = xenora_ref::execute(&code, &input).expect("CPU reference");
        assert_eq!(oracle, wanted, "CPU destination v{vgpr}");
        let actual = context()
            .run_words_typed_image_store(&compiled.msl, ENTRY_POINT, &input, &texture)
            .expect("compiled and completed native Metal typed-store dispatch");
        assert_eq!(actual, wanted, "GPU destination v{vgpr}");
    }
    let level = u32::from(mip);
    let bytes = texture
        .read_back(context().device(), context().queue(), level)
        .expect("read back the written mip level");
    assert_eq!(bytes, expected_texture(&input, mip, level));
}

#[test]
fn translated_image_store_base_level_readback() {
    check_fixture(IMAGE_STORE, false, "image_store.2d.rgba8");
    println!(
        "device={} verified typed image_store RGBA write and texture readback",
        context().device_name()
    );
}

#[test]
fn translated_image_store_explicit_mip_readback() {
    check_fixture(IMAGE_STORE_MIP, true, "image_store_mip.2d.rgba8");
    println!(
        "device={} verified typed image_store_mip RGBA write and texture readback",
        context().device_name()
    );
}

#[test]
fn translated_image_store_partial_dmask_preserves_channels() {
    let input = dmask5_input();
    let texture = upload(&input, false);
    for (vgpr, component) in [(12, 0), (13, 1), (14, 2), (15, 3)] {
        let code = store_destination(IMAGE_STORE_DMASK5, vgpr);
        let compiled = compile(Architecture::Gfx1030, &code).expect("compile partial image store");
        assert!(
            compiled.msl.contains("xenora_store_old"),
            "{}",
            compiled.msl
        );
        let wanted = (0..input.len())
            .map(|lane| {
                if lane % 32 >= 2 {
                    return 0;
                }
                let coord = input[8 + lane];
                let x = (coord & 0xffff) as usize;
                let y = (coord >> 16) as usize;
                let initial = input[64 + y * 8 + x].to_le_bytes();
                let byte = match component {
                    0 => lane as u8 + 1,
                    1 => initial[1],
                    2 => 64,
                    3 => initial[3],
                    _ => unreachable!(),
                };
                (f32::from(byte) / 255.0).to_bits()
            })
            .collect::<Vec<_>>();
        let actual = context()
            .run_words_typed_image_store(&compiled.msl, ENTRY_POINT, &input, &texture)
            .expect("completed native Metal partial typed-store dispatch");
        assert_eq!(actual, wanted, "GPU destination v{vgpr}");
    }
    let mut wanted = texture_bytes(&input, false).0;
    for lane in active_lanes(input.len()) {
        let coord = input[8 + lane];
        let x = (coord & 0xffff) as usize;
        let y = (coord >> 16) as usize;
        let texel = (y * 8 + x) * 4;
        wanted[texel] = lane as u8 + 1;
        wanted[texel + 2] = 64;
    }
    let actual = texture
        .read_back(context().device(), context().queue(), 0)
        .expect("read back partial-store texture");
    assert_eq!(actual, wanted);
}

#[test]
fn typed_image_store_out_of_range_fault_is_refused() {
    let mut input = store_input(false);
    input[8] = packed_i16x2(8, 0);
    let texture = upload(&input, false);
    let compiled = compile(Architecture::Gfx1030, IMAGE_STORE).expect("compile typed image store");
    let error = context()
        .run_words_typed_image_store(&compiled.msl, ENTRY_POINT, &input, &texture)
        .expect_err("the out-of-range active lane must set the store fault");
    assert!(
        error.to_string().contains("outside the resource"),
        "{error}"
    );
}
