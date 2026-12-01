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
    let l0 = [11, 12, 13, 14].repeat(4);
    let l1 = [51, 52, 53, 54].repeat(2);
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
    let sampler = MetalSampler::new(gpu.device(), SamplerDesc::nearest_clamp()).unwrap();
    // At pixel centers the interpolated LOD is 0, 1, 2, 3. Level 3 clamps
    // to the last available mip. The selected channels occupy v2,v3,v4.
    let positions = [[-1., -1., 0., 1.], [3., -1., 0., 1.], [-1., 3., 0., 1.]];
    let attrs = [
        [0.5, 0.5, -0.5, 1.],
        [0.5, 0.5, 7.5, 1.],
        [0.5, 0.5, -0.5, 1.],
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
        [
            11, 13, 14, 255, 51, 53, 54, 255, 91, 93, 94, 255, 91, 93, 94, 255
        ]
    );
}
