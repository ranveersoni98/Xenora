// PHOENIX_V70_DYNAMIC_SAMPLER: guest pixel-shader pattern selecting a
// sampler descriptor through a compact one-word kind-6 root, proven by
// relocation, partitioned away from CBV transfers, bound against the
// pixel stage constants, and planned as a draw-time dynamic sampler.
#[cfg(test)]
#[test]
fn phoenix_v70_dynamic_sampler_plan_and_refusals() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 1,
                    register: 2,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 500,
                    space: 0,
                    count: 2,
                },
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 4,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let words: Vec<u32> = vec![
        0xbe820309, // s_mov_b32 s2, s9
        0xbe890380, // s_mov_b32 s9, 0
        0xbe90030b, // s_mov_b32 s16, s11 (compact lo from kind-6 root)
        0xbe910380, // s_mov_b32 s17, 0 (compact hi)
        0xf40c0104, 0xfa000000, // s_load_dwordx8 s[4:11], s[8:9], 0 (SRV transfer)
        0x8f0e8402, // s_lshl_b32 s14, s2, 4
        0xf4080008, 0x1c000000, // s_load_dwordx4 s[0:3], s[16:17], s14 (dynamic sampler)
        0xbf8cc07f, // s_waitcnt lgkmcnt(0)
        0xf0800f08, 0x00010002, // image_sample at v[2:3], s[4:11], s[0:3]
        0xf8001c0f, 0x00000504, // compressed export
        0xbf810000,
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let record = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 3,
        resource_count: 2,
        vgprs: 16,
        roots: vec![
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 1,
                register: 2,
                user_data: 8,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 2,
                register: 500,
                user_data: 9,
                root_slot: 1,
            },
            NativeRootBinding {
                kind: 6,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 11,
                root_slot: 2,
            },
        ],
        used: vec![
            NativeUsedBinding {
                kind: 0,
                root_kind: 3,
                table_offset_dwords: 0,
                register: 2,
                stride: 4,
                descriptor_words: 8,
                user_data: 8,
                root_slot: 0,
            },
            NativeUsedBinding {
                kind: 2,
                root_kind: 0,
                table_offset_dwords: 0,
                register: 500,
                stride: 0,
                descriptor_words: 4,
                user_data: 9,
                root_slot: 1,
            },
        ],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, rrecord, dynamic, origins) =
        phoenix_v50_relocate_stage(extent, &record).unwrap();
    assert_eq!(dynamic.len(), 1);
    assert_eq!(
        (dynamic[0].dst, dynamic[0].root, dynamic[0].offset),
        (0, 11, 0)
    );
    // Both transfers (static SRV + dynamic sampler) became typed tags.
    assert!(
        !relocated
            .windows(4)
            .any(|w| w == 0xf4080008u32.to_le_bytes())
    );
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&record, &dynamic).unwrap();
    assert!(cbv.is_empty());
    assert_eq!(samplers.len(), 1);
    assert!(srvs.is_empty());
    assert_eq!(
        (samplers[0].dst, samplers[0].parameter, samplers[0].offset),
        (0, 2, 0)
    );
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &rrecord,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &dynamic,
        &origins,
    )
    .unwrap();
    let constant = abi.scalar_constants.iter().find(|c| c.sgpr == 9).unwrap();
    let index = samplers[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    assert_eq!(index.steps().len(), 3);
    assert_eq!(
        index.steps()[0],
        xenora_shader::PhoenixV66Step::Uniform {
            slot: constant.slot,
            word: 0
        }
    );
    assert_eq!(index.steps()[1], xenora_shader::PhoenixV66Step::Const(4));
    assert!(matches!(
        index.steps()[2],
        xenora_shader::PhoenixV66Step::Alu(_)
    ));
    // The index is draw-uniform: a pure function of the bound root constant.
    assert_eq!(
        index
            .eval(|slot, word| (slot == constant.slot && word == 0).then_some(3))
            .unwrap(),
        48
    );
    let bound = vec![PhoenixV70DynamicSampler {
        index,
        ..samplers[0]
    }];
    let pairs = xenora_shader::phoenix_v46_sample_pairs(&relocated).unwrap();
    assert_eq!(pairs, vec![(4, 0)]);
    let (tabi, plan, _) =
        phoenix_v46_texture_plan(&rrecord, layout, &pairs, &bound, &[], &[], &origins, &[]).unwrap();
    assert_eq!(tabi.len(), 1);
    assert!(matches!(
        plan[0].source,
        PhoenixV44Source::NativeTableSrv {
            parameter: 0,
            offset: 0
        }
    ));
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::DynamicTable {
            parameter: 2,
            offset: 0,
            ..
        }
    ));
    let both_arms = [bound[0], bound[0]];
    let (_, shared, _) = phoenix_v46_texture_plan(
        &rrecord, layout, &pairs, &both_arms, &[], &[], &origins, &[],
    ).unwrap();
    assert_eq!(shared, plan);
    let mut conflicting = both_arms;
    conflicting[1].offset += 16;
    assert!(phoenix_v46_texture_plan(
        &rrecord, layout, &pairs, &conflicting, &[], &[], &origins, &[],
    ).is_err());
    // An unclaimed dynamic sampler transfer is refused, never dropped.
    let mut extra = bound.clone();
    extra.push(PhoenixV70DynamicSampler {
        dst: 12,
        ..bound[0]
    });
    assert!(
        phoenix_v46_texture_plan(&rrecord, layout, &pairs, &extra, &[], &[], &origins, &[]).is_err()
    );
    // Producer-consumer audit: overwriting the compact high word with a
    // nonzero value destroys the proof; the load is left untouched and
    // stage analysis then refuses the derived base precisely.
    let mut bad_words = words.clone();
    bad_words[3] = 0xbe91_0385; // s_mov_b32 s17, 5
    let bad_code: Vec<u8> = bad_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let bad_extent = xenora_shader::phoenix_v47_graphics_extent(&bad_code).unwrap();
    let (bad_relocated, _, bad_dynamic, _) =
        phoenix_v50_relocate_stage(bad_extent, &record).unwrap();
    assert!(bad_dynamic.is_empty());
    assert_eq!(
        xenora_shader::phoenix_v66_stage_pointers(&bad_relocated, true, true).unwrap_err(),
        "V66 dynamic SMEM base is a derived pointer, not an entry root"
    );
    // PHOENIX_V70_KIND5_HEAP_ROOT: a kind-5 resource-heap root partitions
    // exactly like a kind-3 table root (4 dwords stay CBV, 8 become a
    // dynamic SRV); every other root kind is still refused.
    let mut kind5 = record.clone();
    kind5.roots[2].kind = 5;
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&kind5, &dynamic).unwrap();
    assert_eq!(cbv, dynamic);
    assert!(samplers.is_empty() && srvs.is_empty());
    let mut wide5 = dynamic[0];
    wide5.dwords = 8;
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&kind5, &[wide5]).unwrap();
    assert!(cbv.is_empty() && samplers.is_empty());
    assert_eq!(srvs.len(), 1);
    assert_eq!(
        (srvs[0].dst, srvs[0].parameter, srvs[0].offset),
        (wide5.dst, 2, wide5.offset)
    );
    let mut bad_width = wide5;
    bad_width.dwords = 16;
    assert!(phoenix_v70_partition_dynamic(&kind5, &[bad_width]).is_err());
    // A transfer whose root is neither kind-3/5 nor kind-6 is refused
    // (kind 4 is an immediate sampler, never a dynamic descriptor root).
    let mut kind4 = record.clone();
    kind4.roots[2].kind = 4;
    assert!(phoenix_v70_partition_dynamic(&kind4, &dynamic).is_err());
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

// PHOENIX_V70_DYNAMIC_SRV: an 8-dword transfer from a kind-3 root is a
// dynamically selected SRV descriptor. It partitions away from CBVs, binds
// no CBV in the stage, and plans as exactly one dynamic texture slot with
// no static-origin slot. The transfer below is a width/root mutation of the
// proven dynamic-sampler transfer (loader-level shape only; the shader-side
// dwordx8 proof is the sibling gate).
#[cfg(test)]
#[test]
fn phoenix_v70_dynamic_srv_plan_and_refusals() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 0,
                    count: 1,
                    register: 2,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 500,
                    space: 0,
                    count: 2,
                },
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 4,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    let h = g.create_com_root_signature_model(dev, model).unwrap();
    let layout = &g.root_signatures[&h];
    let words: Vec<u32> = vec![
        0xbe820309, // s_mov_b32 s2, s9
        0xbe890380, // s_mov_b32 s9, 0
        0xbe90030b, // s_mov_b32 s16, s11 (compact lo from kind-6 root)
        0xbe910380, // s_mov_b32 s17, 0 (compact hi)
        0xf40c0104, 0xfa000000, // s_load_dwordx8 s[4:11], s[8:9], 0 (SRV transfer)
        0x8f0e8402, // s_lshl_b32 s14, s2, 4
        0xf4080008, 0x1c000000, // s_load_dwordx4 s[0:3], s[16:17], s14 (dynamic sampler)
        0xbf8cc07f, // s_waitcnt lgkmcnt(0)
        0xf0800f08, 0x00010002, // image_sample at v[2:3], s[4:11], s[0:3]
        0xf8001c0f, 0x00000504, // compressed export
        0xbf810000,
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let record = NativeRecordCensus {
        slot: "PS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 3,
        resource_count: 2,
        vgprs: 16,
        roots: vec![
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 1,
                register: 2,
                user_data: 8,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 2,
                register: 500,
                user_data: 9,
                root_slot: 1,
            },
            NativeRootBinding {
                kind: 6,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 11,
                root_slot: 2,
            },
        ],
        used: vec![
            NativeUsedBinding {
                kind: 0,
                root_kind: 3,
                table_offset_dwords: 0,
                register: 2,
                stride: 4,
                descriptor_words: 8,
                user_data: 8,
                root_slot: 0,
            },
            NativeUsedBinding {
                kind: 2,
                root_kind: 0,
                table_offset_dwords: 0,
                register: 500,
                stride: 0,
                descriptor_words: 4,
                user_data: 9,
                root_slot: 1,
            },
        ],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, rrecord, dynamic, origins) =
        phoenix_v50_relocate_stage(extent, &record).unwrap();
    assert_eq!(dynamic.len(), 1);
    // 8-dword kind-3 transfer targeting the image resource SGPR s4.
    let mut srv_transfer = dynamic[0];
    srv_transfer.root = record.roots[0].user_data;
    srv_transfer.dst = 4;
    srv_transfer.dwords = 8;
    let (cbv, samplers, srvs) = phoenix_v70_partition_dynamic(&record, &[srv_transfer]).unwrap();
    assert!(cbv.is_empty());
    assert!(samplers.is_empty());
    assert_eq!(srvs.len(), 1);
    assert_eq!(
        (srvs[0].dst, srvs[0].parameter, srvs[0].offset),
        (4, 0, srv_transfer.offset)
    );
    // Width split is exact: 4 dwords on the same root stay a CBV, 16 refuse.
    let mut narrow = srv_transfer;
    narrow.dwords = 4;
    assert_eq!(
        phoenix_v70_partition_dynamic(&record, &[narrow])
            .unwrap()
            .0
            .len(),
        1
    );
    let mut wide = srv_transfer;
    wide.dwords = 16;
    assert!(phoenix_v70_partition_dynamic(&record, &[wide]).is_err());
    // The stage must not bind an 8-dword transfer as a CBV.
    let mut stage_transfer = srv_transfer;
    stage_transfer.root = rrecord.roots[0].user_data;
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &rrecord,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &[stage_transfer],
        &origins,
    )
    .unwrap();
    assert!(
        !bindings
            .iter()
            .any(|b| matches!(b.source, PhoenixV44Source::NativeTableCbvDynamic { .. }))
    );
    assert!(!abi.scalar_buffers.iter().any(|s| s.sgpr == 4));
    // Bind both dynamic indices against this stage's root constants.
    let sampler_index = dynamic[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    let bound_samplers = vec![PhoenixV70DynamicSampler {
        dst: dynamic[0].dst,
        parameter: 2,
        offset: dynamic[0].offset,
        index: sampler_index,
    }];
    let srv_index = srvs[0]
        .index
        .bind_entries(|sgpr| {
            abi.scalar_constants
                .iter()
                .find(|c| c.sgpr == sgpr)
                .map(|c| (c.slot, c.word))
        })
        .unwrap();
    let bound_srvs = vec![PhoenixV70DynamicSrv {
        index: srv_index,
        ..srvs[0]
    }];
    // The SRV-heap binding check admits the native dynamic source.
    let srv_binding = PhoenixV44Binding {
        metal: 1,
        bytes: 32,
        visibility: 5,
        source: PhoenixV44Source::NativeTableSrvDynamic {
            parameter: 0,
            offset: 0,
            index: srv_index,
        },
    };
    assert_eq!(
        phoenix_v44_check_binding(layout, &srv_binding).unwrap(),
        None
    );
    let pairs = xenora_shader::phoenix_v46_sample_pairs(&relocated).unwrap();
    assert_eq!(pairs, vec![(4, 0)]);
    let (tabi, plan, origin_slots) = phoenix_v46_texture_plan(
        &rrecord,
        layout,
        &pairs,
        &bound_samplers,
        &bound_srvs,
        &[],
        &origins,
        &[],
    )
    .unwrap();
    assert_eq!(tabi.len(), 1);
    assert!(matches!(
        plan[0].source,
        PhoenixV44Source::NativeTableSrvDynamic {
            parameter: 0,
            offset: 0,
            ..
        }
    ));
    assert!(matches!(
        plan[0].sampler_source,
        PhoenixV46SamplerSource::DynamicTable {
            parameter: 2,
            offset: 0,
            ..
        }
    ));
    assert!(origin_slots.is_empty());
    // An unclaimed dynamic SRV transfer is refused, never dropped.
    let mut extra = bound_srvs.clone();
    extra.push(PhoenixV70DynamicSrv {
        dst: 12,
        ..bound_srvs[0]
    });
    assert!(
        phoenix_v46_texture_plan(
            &rrecord,
            layout,
            &pairs,
            &bound_samplers,
            &extra,
            &[],
            &origins,
            &[]
        )
        .is_err()
    );
    // A mismatched SRV table root is a hard reject.
    let mut bad = rrecord.clone();
    bad.roots[0].user_data = 99;
    assert!(
        phoenix_v46_texture_plan(
            &bad,
            layout,
            &pairs,
            &bound_samplers,
            &bound_srvs,
            &[],
            &origins,
            &[]
        )
        .is_err()
    );
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_descriptor_resolves_live_slot() {
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let root = phoenix_v66_test_layout(&mut g, device);
    let heap = g.create_descriptor_heap(device, 0, 16, true).unwrap();
    let buffer = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 1024,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            None,
        )
        .unwrap();
    for (i, b) in g
        .resources
        .get_mut(&buffer)
        .unwrap()
        .data
        .iter_mut()
        .enumerate()
    {
        *b = (i % 253) as u8 + 1;
    }
    let cpu = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    g.create_constant_buffer_view(
        buffer,
        &ConstantBufferViewDesc {
            offset_bytes: 256,
            size_bytes: 512,
        },
        cpu.offset(3).unwrap(),
    )
    .unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.srv_heap = Some(heap.id);
    st.bindings.tables[1] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
    st.bindings.table_revisions[1] = Some(g.descriptor_heaps[&heap.id].revision);
    st.bindings.root_constants.insert(0, vec![2, 0, 0, 0]);
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(0);
    let code: Vec<u8> = PHOENIX_V66_TEST_PROGRAM
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let t = xenora_shader::phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
    let index = t[0]
        .index
        .bind_entries(|r| (r == 2).then_some((1, 0)))
        .unwrap();
    let plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![
            PhoenixV44Binding {
                metal: 1,
                bytes: 4,
                visibility: 5,
                source: PhoenixV44Source::Constants {
                    parameter: 0,
                    register: 0,
                    space: 0,
                    first: 0,
                },
            },
            PhoenixV44Binding {
                metal: 2,
                bytes: 65536,
                visibility: 5,
                source: PhoenixV44Source::NativeTableCbvDynamic {
                    parameter: 1,
                    offset: 0x20,
                    index,
                    required_bytes: 80,
                },
            },
        ],
        textures: Vec::new(),
        color: 28,
        additional_formats: Vec::new(),
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    // index = 2 << 5 = 64; byte 0x20 + 64 = 96 = native dword 24 = slot 3.
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    let window = &streams[1].bytes;
    assert_eq!(window.len(), 65536);
    assert_eq!(&window[..512], &g.resources[&buffer].data[256..768]);
    assert!(window[512..].iter().all(|b| *b == 0));
    // A different live index selects slot 4, which holds no CBV: refused,
    // never substituted with a neighbouring descriptor.
    st.bindings.root_constants.insert(0, vec![3, 0, 0, 0]);
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    // An index that is not descriptor aligned is refused.
    st.bindings.root_constants.insert(0, vec![0, 0, 0, 0]);
    let mut odd = plan.clone();
    if let PhoenixV44Source::NativeTableCbvDynamic { ref mut offset, .. } = odd.bindings[1].source {
        *offset = 0x24;
    }
    assert!(g.phoenix_v44_constants(&st, &odd, device, &m).is_err());
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
}

