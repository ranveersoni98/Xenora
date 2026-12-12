#[cfg(test)]
#[test]
fn phoenix_v44_exact_table_and_root_identity() {
    let ranges = vec![
        Rts0Range {
            kind: 0,
            count: 4,
            register: 0,
            space: 0,
            flags: 0,
            offset: 0,
        },
        Rts0Range {
            kind: 2,
            count: 3,
            register: 7,
            space: 3,
            flags: 0,
            offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
        },
    ];
    assert_eq!(phoenix_v44_cbv_offset(&ranges, 8, 3).unwrap(), 5);
    assert!(phoenix_v44_cbv_offset(&ranges, 8, 0).is_err());
    assert!(phoenix_v44_cbv_offset(&ranges, 10, 3).is_err());
    // Slot-first lookup disambiguates the descriptor dword position.
    assert_eq!(phoenix_v44_cbv_slot(&ranges, 5, 8).unwrap(), 3);
    assert!(phoenix_v44_cbv_slot(&ranges, 5, 7).is_err());
    assert!(phoenix_v44_cbv_slot(&ranges, 3, 8).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v44_root_constants_are_not_invented() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 1,
            binding: Binding::Constants {
                register: 5,
                space: 0,
                count: 4,
            },
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    let mut plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![PhoenixV44Binding {
            metal: 1,
            bytes: 8,
            visibility: 1,
            source: PhoenixV44Source::Constants {
                parameter: 0,
                register: 5,
                space: 0,
                first: 1,
            },
        }],
        textures: Vec::new(),
        color: 28,
        additional_formats: Vec::new(),
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    st.bindings.root_constants.insert(0, vec![0, 7, 9, 0]);
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(1);
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    st.bindings
        .phoenix_v44_written
        .entry(0)
        .or_default()
        .insert(2);
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    assert_eq!(streams[0].slot, 1);
    assert_eq!(
        streams[0].bytes,
        [7u32.to_le_bytes(), 9u32.to_le_bytes()].concat()
    );
    plan.bindings[0].visibility = 5;
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    st.bindings.clear_root_bindings();
    assert!(st.bindings.phoenix_v44_written.is_empty());
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_root_window_copies_only_resource_bytes() {
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 5,
            binding: Binding::Descriptor {
                kind: 2,
                register: 0,
                space: 0,
                flags: 0,
            },
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let buffer = g
        .create_committed_resource(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Buffer,
                width: 512,
                height: 1,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: false,
            },
            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
            None,
        )
        .unwrap();
    let len = g.resources[&buffer].data.len();
    for (i, b) in g
        .resources
        .get_mut(&buffer)
        .unwrap()
        .data
        .iter_mut()
        .enumerate()
    {
        *b = (i % 251) as u8 + 1;
    }
    let base = 0x1_0000_0000u64;
    g.reserve_gpu_address(device, base, len as u64).unwrap();
    g.map_gpu_address(device, base, len as u64, buffer, 0)
        .unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.root_cbvs.insert(0, base);
    let source = PhoenixV44Source::Direct {
        parameter: 0,
        register: 0,
        space: 0,
        kind: 2,
        dynamic: true,
    };
    let mut plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![PhoenixV44Binding {
            metal: 1,
            bytes: 65536,
            visibility: 5,
            source,
        }],
        textures: Vec::new(),
        color: 28,
        additional_formats: Vec::new(),
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let m = GuestMemory::new();
    let streams = g.phoenix_v44_constants(&st, &plan, device, &m).unwrap();
    let window = &streams[0].bytes;
    assert_eq!(window.len(), 65536);
    assert_eq!(&window[..len], &g.resources[&buffer].data[..]);
    assert!(window[len..].iter().all(|b| *b == 0));
    // Without the dynamic contract the same 64 KiB extent must not be read.
    plan.bindings[0].source = PhoenixV44Source::Direct {
        parameter: 0,
        register: 0,
        space: 0,
        kind: 2,
        dynamic: false,
    };
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
    // A dynamic root must be declared with the full window.
    plan.bindings[0].source = source;
    plan.bindings[0].bytes = 256;
    assert!(g.phoenix_v44_constants(&st, &plan, device, &m).is_err());
}


#[cfg(test)]
#[test]
fn rect_expansion_completes_fourth_corner_and_emits_both_triangles() {
    use xenora_shader::{VertexAttribute, VertexFormat};
    // One rectangle, stride 16: float4 position at 0. Vertices are the
    // top-left, bottom-left, bottom-right corners; the corner between the
    // other two is v1, so v3 = v0 + v2 - v1 = (1, 0), the top-right.
    let vert = |x: f32, y: f32| {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&x.to_le_bytes());
        b[4..8].copy_from_slice(&y.to_le_bytes());
        b
    };
    let mut staged = Vec::new();
    for (x, y) in [(0.0f32, 0.0f32), (0.0, 1.0), (1.0, 1.0)] {
        staged.extend_from_slice(&vert(x, y));
    }
    let attrs = [VertexAttribute {
        vgpr: 0,
        buffer: 0,
        offset: 0,
        format: VertexFormat::Float32x4,
    }];
    let out = GraphicsContext::expand_rect_vertices(&staged, 16, &attrs).unwrap();
    assert_eq!(out.len(), 6 * 16);
    let at = |i: usize| &out[i * 16..(i + 1) * 16];
    assert_eq!(at(0), &staged[0..16]);
    assert_eq!(at(1), &staged[16..32]);
    assert_eq!(at(2), &staged[32..48]);
    assert_eq!(at(3), &staged[0..16]);
    assert_eq!(at(4), &staged[32..48]);
    let fourth = at(5);
    let fx = f32::from_le_bytes([fourth[0], fourth[1], fourth[2], fourth[3]]);
    let fy = f32::from_le_bytes([fourth[4], fourth[5], fourth[6], fourth[7]]);
    assert_eq!((fx, fy), (1.0, 0.0));
    // Rejected shapes stay rejected.
    assert!(GraphicsContext::expand_rect_vertices(&staged[..32], 16, &attrs).is_none());
    assert!(GraphicsContext::expand_rect_vertices(&staged, 0, &attrs).is_none());
}
