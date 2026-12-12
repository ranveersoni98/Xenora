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

