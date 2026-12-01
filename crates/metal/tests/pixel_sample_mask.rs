// SPDX-License-Identifier: GPL-3.0-or-later
use xenora_metal::{
    MetalRgba8Texture, MetalRgba8TextureDesc, MetalSampler, NativeCompute, Rgba8MipLevel,
};
use xenora_shader::{
    Architecture, CompileError, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics,
};
use xenora_texture::SamplerDesc;

const VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");

// Same program as pixel-sample-mask.s, changing only DMASK. v2 and v3
// are both coordinates and result registers; unused destinations stay live.
fn pixel_shader(mask: u8) -> Vec<u8> {
    [
        0xc8080000u32,
        0xc8090001,
        0xc80c0100,
        0xc80d0101,
        0x7e080280,
        0x7e0a02f2,
        0xf09c0008 | u32::from(mask) << 8,
        0x00400202,
        0xf800180f,
        0x05040302,
        0xbf810000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect()
}

const SAMPLE: usize = 24;

#[test]
fn malformed_masks_and_register_spans_fail_at_the_sample() {
    for (label, mask, byte, value) in [
        ("empty mask", 0, SAMPLE + 1, 0),
        ("two destinations starting at v255", 5, SAMPLE + 5, 255),
        ("three destinations starting at v254", 13, SAMPLE + 5, 254),
        ("four destinations starting at v253", 15, SAMPLE + 5, 253),
        ("coordinate pair starting at v255", 5, SAMPLE + 4, 255),
        ("16-bit sample data", 5, SAMPLE + 7, 0x80),
    ] {
        let mut pixel = pixel_shader(mask);
        pixel[byte] = value;
        let error = compile_graphics(Architecture::Gfx1030, VS, &pixel).unwrap_err();
        assert!(
            matches!(error, CompileError::GraphicsStage {stage: "pixel", ref error}
            if matches!(**error, CompileError::Decode(ref e) if e.offset == SAMPLE)),
            "{label}: {error:?}"
        );
    }
}

#[test]
fn packed_destinations_can_end_at_v255() {
    // Replicate the last selected component into MRT0. Reading v255 also
    // checks that the last packed destination was actually initialized.
    for (mask, first) in [(8, 255), (5, 254), (13, 253), (15, 252)] {
        let mut pixel = pixel_shader(mask);
        pixel[SAMPLE + 5] = first;
        pixel[SAMPLE + 12..SAMPLE + 16].fill(255);
        compile_graphics(Architecture::Gfx1030, VS, &pixel)
            .unwrap_or_else(|error| panic!("mask {mask:#x}, first v{first}: {error:?}"));
    }
}

// The triangle samples the right-hand texel at (1,1). Before the sample,
// its output registers contain [1.0, 1.0, 0.0, 1.0].
const PIXELS: [[u8; 4]; 15] = [
    [17, 255, 0, 255],
    [53, 255, 0, 255],
    [17, 53, 0, 255],
    [91, 255, 0, 255],
    [17, 91, 0, 255],
    [53, 91, 0, 255],
    [17, 53, 91, 255],
    [137, 255, 0, 255],
    [17, 137, 0, 255],
    [53, 137, 0, 255],
    [17, 53, 137, 255],
    [91, 137, 0, 255],
    [17, 91, 137, 255],
    [53, 91, 137, 255],
    [17, 53, 91, 137],
];

// Both coordinates and packed outputs can overlap at v254/v255.
fn high_register_sample_shader(mask: u8) -> Vec<u8> {
    let selected = mask.count_ones() as usize;
    let first = 256 - selected;
    let mut pixel = pixel_shader(mask);
    pixel[SAMPLE + 4] = 254;
    pixel[SAMPLE + 5] = first as u8;
    for j in 0..selected {
        pixel[SAMPLE + 12 + j] = (first + j) as u8;
    }
    // Move the original coordinates into their high registers before sampling.
    pixel.splice(
        SAMPLE..SAMPLE,
        [0x7ffc0302u32, 0x7ffe0303u32]
            .into_iter()
            .flat_map(u32::to_le_bytes),
    );
    pixel
}

#[test]
fn each_mask_emits_one_texture_sample() {
    for mask in 1..=15 {
        let code = compile_graphics(Architecture::Gfx1030, VS, &pixel_shader(mask))
            .unwrap_or_else(|e| panic!("DMASK {mask:#x}: {e:?}"));
        assert_eq!(code.msl.matches(".sample(").count(), 1, "DMASK {mask:#x}");
    }
}

fn readback(programs: impl IntoIterator<Item = (Vec<u8>, [u8; 4])>) {
    readback_texture([2, 1], &[211, 213, 219, 223, 17, 53, 91, 137], programs);
}

fn readback_texture(
    [width, height]: [usize; 2],
    texels: &[u8],
    programs: impl IntoIterator<Item = (Vec<u8>, [u8; 4])>,
) {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = NativeCompute::new().unwrap();
    let texture = MetalRgba8Texture::upload(
        gpu.device(),
        MetalRgba8TextureDesc::new(width, height, 1).unwrap(),
        &[Rgba8MipLevel::new_packed(0, width, height, texels)],
    )
    .unwrap();
    let sampler = MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).unwrap();
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    for (pixel, expected) in programs {
        let shader = compile_graphics(Architecture::Gfx1030, VS, &pixel).unwrap();
        let frame = gpu
            .render_rgba8_sampled(
                &shader.msl,
                [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
                &positions,
                &[[1., 1., 0., 1.]; 3],
                [1, 1],
                [0; 4],
                Some((&texture, &sampler)),
            )
            .unwrap();
        assert_eq!(frame, expected, "shader bytes: {pixel:02x?}");
    }
}

#[test]
#[ignore = "requires a native Metal device with validation"]
fn all_masks_preserve_and_pack_pixel_channels() {
    readback((1..=15).map(|mask| (pixel_shader(mask), PIXELS[usize::from(mask - 1)])));
}

#[test]
#[ignore = "requires a native Metal device with validation"]
fn full_mask_overlap_control() {
    let single = pixel_shader(15);
    let mut chained = single.clone();
    // Sample again using the first sample's (R, G) as coordinates. The
    // first draw reads the right texel at (1, 1); 17/255 now selects left.
    chained.splice(
        SAMPLE + 8..SAMPLE + 8,
        single[SAMPLE..SAMPLE + 8].iter().copied(),
    );
    readback([(single, PIXELS[14]), (chained, [211, 213, 219, 223])]);
}

#[test]
#[ignore = "requires a native Metal device with validation"]
fn high_overlap_packed_masks_preserve_pixel_channels() {
    // Coordinates use v254/v255 and every packed destination ends at v255.
    readback((1u8..=15).map(|mask| {
        (
            high_register_sample_shader(mask),
            PIXELS[usize::from(mask - 1)],
        )
    }));
}

fn dependent_sample_shader(mask: u8) -> Vec<u8> {
    let mut pixel = high_register_sample_shader(mask);
    let sample_start = SAMPLE + 8;
    let sample_end = sample_start + 8;
    let sample: [u8; 8] = pixel[sample_start..sample_end].try_into().unwrap();
    pixel.splice(sample_end..sample_end, sample);
    pixel
}

#[test]
fn each_dependent_sample_emits_one_texture_read() {
    for mask in 1..=15 {
        let code = compile_graphics(Architecture::Gfx1030, VS, &dependent_sample_shader(mask))
            .unwrap_or_else(|error| panic!("DMASK {mask:#x}: {error:?}"));
        assert_eq!(code.msl.matches(".sample(").count(), 2, "DMASK {mask:#x}");
    }
}

#[test]
#[ignore = "requires a native Metal device with validation"]
fn dependent_samples_use_updated_high_register_coordinates() {
    // Row-major 2x2: top-left, top-right, bottom-left, bottom-right.
    // The first sample reads bottom-right, whose channels are all below 0.5.
    // One packed component should update only y (stale y reads bottom row),
    // while more components should update x and y (stale x or y reads the
    // wrong texel).
    let texels: [[u8; 4]; 4] = [
        [23, 37, 71, 107],
        [149, 163, 181, 199],
        [211, 223, 227, 233],
        [17, 53, 91, 113],
    ];
    readback_texture(
        [2, 2],
        texels.as_flattened(),
        (1u8..=15).map(|mask| {
            let texel = if mask.count_ones() == 1 {
                texels[1]
            } else {
                texels[0]
            };
            let mut expected = [255, 255, 0, 255];
            let mut slot = 0;
            for (channel, value) in texel.into_iter().enumerate() {
                if mask & (1 << channel) != 0 {
                    expected[slot] = value;
                    slot += 1;
                }
            }
            (dependent_sample_shader(mask), expected)
        }),
    );
}
