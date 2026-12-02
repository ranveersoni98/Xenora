// SPDX-License-Identifier: GPL-3.0-or-later
use xenora_metal::{
    MetalRgba8Texture, MetalRgba8TextureDesc, MetalSampler, NativeCompute, Rgba8MipLevel,
};
use xenora_shader::{
    Architecture, CompileError, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics,
};
use xenora_texture::SamplerDesc;

const VS: &[u8] = include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin");

fn pixel_shader(with_lod: bool) -> Vec<u8> {
    // LLVM gfx1030 Wave32: interpolate attr0.x/y into v2:v3, optionally
    // attr0.z into v4. v5 is the untouched framebuffer alpha.
    let mut words = vec![0xc8080000u32, 0xc8090001, 0xc80c0100, 0xc80d0101];
    if with_lod {
        words.extend([0xc8100200, 0xc8110201]);
    }
    words.extend([
        0x7e0a02f2, 0xf0900d08, 0x00400202, // image_sample_l v[2:4], v[2:4], mask RBA
        0xf800180f, 0x05040302, 0xbf810000,
    ]);
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn explicit_level_must_be_initialized_before_overlapping_write() {
    let error = compile_graphics(Architecture::Gfx1030, VS, &pixel_shader(false)).unwrap_err();
    assert!(
        matches!(error, CompileError::GraphicsStage { stage:"pixel", error: ref inner }
        if matches!(**inner,CompileError::Verify{offset:20,reason:"source VGPR is uninitialized or reserved"})),
        "{error:?}"
    );
}

#[test]
#[cfg_attr(not(feature = "gpu-tests"), ignore = "requires native Metal")]
fn interpolated_lod_selects_distinct_mips_in_one_draw() {
    let shader = compile_graphics(Architecture::Gfx1030, VS, &pixel_shader(true)).unwrap();
    assert_eq!(shader.msl.matches(".sample(").count(), 1);
    let gpu = NativeCompute::new().unwrap();
    let l0 = [
        11, 12, 13, 14, 21, 22, 23, 24, 31, 32, 33, 34, 41, 42, 43, 44,
    ];
    let l1 = [51, 52, 53, 54, 61, 62, 63, 64];
    let l2 = [91, 92, 93, 94];
    let levels = [
        Rgba8MipLevel::new_packed(0, 4, 1, &l0),
        Rgba8MipLevel::new_packed(1, 2, 1, &l1),
        Rgba8MipLevel::new_packed(2, 1, 1, &l2),
    ];
    let texture = MetalRgba8Texture::upload(
        gpu.device(),
        MetalRgba8TextureDesc::new(4, 1, 3).unwrap(),
        &levels,
    )
    .unwrap();
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    let nearest = SamplerDesc::nearest_clamp();
    // Each row names the expected texels directly (R,B,A from the texture,
    // then the original v5). U at the four pixel centers is 1/8,3/8,5/8,7/8.
    const LEVEL0_X0: [u8; 4] = [11, 13, 14, 255];
    const LEVEL0_X1: [u8; 4] = [21, 23, 24, 255];
    const LEVEL1_X0: [u8; 4] = [51, 53, 54, 255];
    const LEVEL1_X1: [u8; 4] = [61, 63, 64, 255];
    const LEVEL2_X0: [u8; 4] = [91, 93, 94, 255];
    for (first_lod, desc, expected) in [
        (0.0, nearest, [LEVEL0_X0, LEVEL1_X0, LEVEL2_X0, LEVEL2_X0]), // level 3 clamps to the texture extent
        (-0.75, nearest, [LEVEL0_X0, LEVEL0_X1, LEVEL1_X1, LEVEL2_X0]), // nearest levels 0,0,1,2
        (-0.25, nearest, [LEVEL0_X0, LEVEL1_X0, LEVEL2_X0, LEVEL2_X0]), // nearest levels 0,1,2,2
        (
            0.0,
            nearest.with_lod_range(1.0, 1.0),
            [LEVEL1_X0, LEVEL1_X0, LEVEL1_X1, LEVEL1_X1],
        ),
    ] {
        let sampler = MetalSampler::new(gpu.device(), desc).unwrap();
        let left = first_lod - 0.5;
        let attrs = [
            [0., 0.5, left, 1.],
            [2., 0.5, left + 8., 1.],
            [0., 0.5, left, 1.],
        ];
        let frame = gpu
            .render_rgba8_sampled(
                &shader.msl,
                [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
                &positions,
                &attrs,
                [4, 1],
                [0; 4],
                Some((&texture, &sampler)),
            )
            .unwrap();
        assert_eq!(
            frame,
            expected.as_flattened(),
            "first LOD {first_lod}, sampler {desc:?}"
        );
    }
}

#[test]
#[cfg_attr(
    not(feature = "gpu-tests"),
    ignore = "requires resident Metal textures"
)]
fn explicit_lod_draw_observes_only_the_updated_resident_mip() {
    use xenora_metal::{GuestGpuAddress, HeapArena, HeapConfig};
    let shader = compile_graphics(Architecture::Gfx1030, VS, &pixel_shader(true)).unwrap();
    let gpu = NativeCompute::new().unwrap();
    let arena = HeapArena::new(&gpu, HeapConfig::native_shared(64 * 1024)).unwrap();
    let mut texture = arena
        .allocate_rgba8_texture(
            GuestGpuAddress(0x1000),
            MetalRgba8TextureDesc::new(2, 1, 2).unwrap(),
        )
        .unwrap();
    let base = [11, 12, 13, 14, 21, 22, 23, 24];
    texture
        .upload_mip(&Rgba8MipLevel::new_packed(0, 2, 1, &base))
        .unwrap();
    let sampler = MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).unwrap();
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    // Pixel centers have LOD 0 and 1. Both sample U=.75: the first reads
    // x=1 of level zero; the second reads the sole texel of level one.
    let attrs = [
        [0.75, 0.5, -0.5, 1.],
        [0.75, 0.5, 3.5, 1.],
        [0.75, 0.5, -0.5, 1.],
    ];
    for (mip, expected) in [
        ([51, 52, 53, 54], [21, 23, 24, 255, 51, 53, 54, 255]),
        ([91, 92, 93, 94], [21, 23, 24, 255, 91, 93, 94, 255]),
    ] {
        texture
            .upload_mip(&Rgba8MipLevel::new_packed(1, 1, 1, &mip))
            .unwrap();
        let pixels = gpu
            .render_rgba8_sampled_heap(
                &shader.msl,
                [VERTEX_ENTRY_POINT, PIXEL_ENTRY_POINT],
                &positions,
                &attrs,
                [2, 1],
                [0; 4],
                &texture,
                &sampler,
            )
            .unwrap();
        assert_eq!(pixels, expected);
    }
}
