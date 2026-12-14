#[cfg(test)]
#[test]
fn phoenix_v46_descriptor_width_is_not_cbv_size() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Table(vec![Rts0Range {
                kind: 2,
                count: 1,
                register: 2,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        }],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    // Authored scalar-buffer load, 16 bytes at offset 64; descriptor itself
    // remains four dwords. Decoder supplies the required resource extent.
    let code: Vec<u8> = [0xf4280000u32, 0xfa000040, 0xbf8cc07f, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: 16,
        wave32: false,
        root_count: 1,
        resource_count: 1,
        vgprs: 8,
        roots: vec![NativeRootBinding {
            kind: 3,
            table_offset_dwords: 0,
            words: 1,
            register: 2,
            user_data: 0,
            root_slot: 0,
        }],
        used: vec![NativeUsedBinding {
            kind: 2,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 2,
            stride: 0,
            descriptor_words: 4,
            user_data: 0,
            root_slot: 0,
        }],
    };
    let extent = xenora_shader::phoenix_v45_descriptor_loads(&code).unwrap();
    assert_eq!(extent.get(&0), Some(&80));
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v44_stage(
        &code,
        &r,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
    )
    .unwrap();
    assert_eq!(abi.constant_buffers[0].size, 80);
    assert_eq!(bindings[0].bytes, 80);
    let mut bad = r.clone();
    bad.used[0].descriptor_words = 64;
    assert!(
        GraphicsContext::phoenix_v44_stage(
            &code,
            &bad,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new()
        )
        .is_err()
    );
    bad = r.clone();
    bad.used[0].user_data = 4;
    assert!(
        GraphicsContext::phoenix_v44_stage(
            &code,
            &bad,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new()
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v46_sample_plan_static_and_dynamic() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let sampler = [0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 3, 2, 5];
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![sampler],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 2,
                    register: 4,
                    space: 1,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 1,
                    register: 7,
                    space: 2,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let u = vec![
        NativeUsedBinding {
            kind: 0,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 4,
            stride: 0,
            descriptor_words: 8,
            user_data: 0,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 1,
            root_kind: 4,
            table_offset_dwords: 0,
            register: 3,
            stride: 0,
            descriptor_words: 4,
            user_data: 8,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 0,
            root_kind: 3,
            table_offset_dwords: 8,
            register: 5,
            stride: 0,
            descriptor_words: 8,
            user_data: 12,
            root_slot: 0,
        },
        NativeUsedBinding {
            kind: 1,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 7,
            stride: 0,
            descriptor_words: 4,
            user_data: 20,
            root_slot: 1,
        },
    ];
    let r = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: 4,
        wave32: false,
        root_count: 4,
        resource_count: 4,
        vgprs: 8,
        roots: u
            .iter()
            .map(|x| NativeRootBinding {
                kind: u32::from(x.root_kind),
                table_offset_dwords: x.table_offset_dwords,
                words: if x.root_kind == 4 { 0 } else { 1 },
                register: x.register,
                user_data: x.user_data,
                root_slot: x.root_slot,
            })
            .collect(),
        used: u,
    };
    let (abi, plan, _) =
        phoenix_v46_texture_plan(&r, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[], &[]).unwrap();
    assert_eq!(abi.len(), 2);
    assert_eq!(plan[1].texture, 1);
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::Static {
            register: 3,
            space: 2,
            ..
        }
    ));
    assert!(matches!(
        plan[1].sampler_source,
        PhoenixV46SamplerSource::Table {
            register: 7,
            space: 2,
            ..
        }
    ));
    assert!(phoenix_v46_texture_plan(&r, layout, &[(0, 8)], &[], &[], &[], &[], &[]).is_err());
    // PHOENIX_XBOX_IMMEDIATE_SAMPLER: with no RTS0 static sampler matching
    // register 3, proven immediate words at the sampler quad (first pair
    // sampler SGPR 8) bind as Immediate instead of refusing.
    g.root_signatures
        .get_mut(&h)
        .unwrap()
        .model
        .static_samplers
        .clear();
    let layout = &g.root_signatures[&h];
    let (_, plan, _) = phoenix_v46_texture_plan(
        &r,
        layout,
        &[(0, 8), (12, 20)],
        &[],
        &[],
        &[],
        &[],
        &[(8, [0x92, 0, 0, 0])],
    )
    .unwrap();
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::Immediate { words: [0x92, 0, 0, 0] }
    ));
    let mut bad = r.clone();
    bad.used[0].register = 99;
    assert!(
        phoenix_v46_texture_plan(&bad, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[], &[]).is_err()
    );
    let mut bad = r.clone();
    bad.roots[0].user_data = 4;
    assert!(
        phoenix_v46_texture_plan(&bad, layout, &[(0, 8), (12, 20)], &[], &[], &[], &[], &[]).is_err()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v46_immediate_sampler_decode() {
    // Published SQ_IMG_SAMP example vectors: point/mip-point with
    // wrap/mirror/clamp addressing, 0.5 LOD bias, LOD 1.0..5.25 and an
    // opaque-white border; the bias/LOD range put it outside the V46
    // sampler contract, so validation refuses even though decoding is
    // exact.
    let point =
        phoenix_v46_immediate_sampler(&[0x3088, 0x0054_0100, 0x1400_0080, 0x8000_0000]).unwrap();
    assert_eq!(point.filter, 0);
    assert_eq!(
        [point.address_u, point.address_v, point.address_w],
        [1, 2, 3]
    );
    assert_eq!(point.mip_lod_bias, 0.5);
    assert_eq!(point.min_lod, 1.0);
    assert_eq!(point.max_lod, 5.25);
    assert_eq!(point.border_color, [1., 1., 1., 1.]);
    assert!(phoenix_v46_validate_sampler(&point).is_err());
    let aniso =
        phoenix_v46_immediate_sampler(&[0x369E, 0x00FF_F000, 0x18F0_3E00, 0x8000_0000]).unwrap();
    assert_eq!(aniso.filter, 0x55);
    assert_eq!(
        [aniso.address_u, aniso.address_v, aniso.address_w],
        [4, 5, 3]
    );
    assert_eq!(aniso.mip_lod_bias, -2.0);
    // Word0 0x369E bits 9-11 = 3 (anisotropy x8); validation still refuses
    // this vector on its nonzero LOD bias, not on the filter.
    assert_eq!(aniso.max_aniso_ratio_log2, 3);
    assert!(phoenix_v46_validate_sampler(&aniso).is_err());
    // Splash PS vector: wrap x3, aniso-linear/mip-linear, ratio code 2
    // (x4), bias 0, LOD 0..12.0 — validates as-is.
    let splash =
        phoenix_v46_immediate_sampler(&[0x400, 0x00c0_0000, 0x18f0_0000, 0]).unwrap();
    assert_eq!(splash.filter, 0x55);
    assert_eq!(
        [splash.address_u, splash.address_v, splash.address_w],
        [1, 1, 1]
    );
    assert_eq!(splash.max_aniso_ratio_log2, 2);
    assert_eq!(splash.mip_lod_bias, 0.0);
    assert_eq!(splash.min_lod, 0.0);
    assert_eq!(splash.max_lod, 12.0);
    assert!(phoenix_v46_validate_sampler(&splash).is_ok());
    // All-clamp point/no-mip words validate as-is.
    let clamp = phoenix_v46_immediate_sampler(&[0x92, 0, 0, 0]).unwrap();
    assert_eq!(clamp.filter, 0);
    assert_eq!(
        [clamp.address_u, clamp.address_v, clamp.address_w],
        [3, 3, 3]
    );
    assert!(phoenix_v46_validate_sampler(&clamp).is_ok());
}

