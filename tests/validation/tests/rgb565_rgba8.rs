// SPDX-License-Identifier: GPL-3.0-or-later
#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const CODE: &[u8] = include_bytes!("../../../fixtures/rdna2/rgb565-rgba8.bin");

fn rgba(word: u32) -> u32 {
    let color = u32::from(word as u16);
    let r = color / 2048;
    let g = color / 32 % 64;
    let b = color % 32;
    u32::from_le_bytes([
        (r * 33 / 4) as u8,
        (g * 65 / 16) as u8,
        (b * 33 / 4) as u8,
        255,
    ])
}

fn check(mut run: impl FnMut(&[u32]) -> Vec<u32>) {
    let input: Vec<_> = (0..=65535u32).map(|n| n | ((!n) << 16)).collect();
    // 2047 is below both interpreter limits and splits inside a wave.
    for batch in input.chunks(2047) {
        let actual = run(batch);
        assert_eq!(actual.len(), batch.len());
        for (&word, pixel) in batch.iter().zip(actual) {
            assert_eq!(pixel, rgba(word), "RGB565 input {word:#010x}");
        }
    }
}

#[test]
fn all_colors_on_both_interpreters() {
    compile(Architecture::Gfx1030, CODE).unwrap();
    check(|words| xenora_ref::execute(CODE, words).unwrap());
    check(|words| independent_ref::execute(CODE, words).unwrap());
}

#[test]
#[ignore = "requires native Metal with API and shader validation"]
fn all_colors_on_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let shader = compile(Architecture::Gfx1030, CODE).unwrap();
    let device = xenora_metal::NativeCompute::new().unwrap();
    check(|words| device.run_words(&shader.msl, ENTRY_POINT, words).unwrap());
}
