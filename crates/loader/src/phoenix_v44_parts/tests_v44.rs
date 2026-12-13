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

#[cfg(test)]
#[test]
fn rect_expansion_matches_reference_on_randomized_inputs() {
    use xenora_shader::{VertexAttribute, VertexFormat};
    // Straightforward reference implementing the documented semantics
    // directly (candidate list for the corner, per-component loops, a
    // fresh fourth vertex per rectangle), against which the optimized
    // expansion must produce identical bytes.
    fn reference(staged: &[u8], stride: usize, attributes: &[VertexAttribute]) -> Option<Vec<u8>> {
        if stride == 0 || staged.len() % (3 * stride) != 0 {
            return None;
        }
        fn v<'a>(b: &'a [u8], stride: usize, i: usize) -> &'a [u8] {
            &b[i * stride..(i + 1) * stride]
        }
        let position = attributes.iter().find(|a| {
            a.buffer == 0
                && matches!(
                    a.format,
                    VertexFormat::Float32x2 | VertexFormat::Float32x3 | VertexFormat::Float32x4
                )
                && (a.offset as usize) + 8 <= stride
        });
        let mut out = Vec::new();
        for rect in staged.chunks_exact(3 * stride) {
            let corner = match position {
                None => 1,
                Some(attr) => {
                    let at = attr.offset as usize;
                    let xy = |i: usize| {
                        let b = &v(rect, stride, i)[at..];
                        (
                            f32::from_le_bytes(b[0..4].try_into().unwrap()),
                            f32::from_le_bytes(b[4..8].try_into().unwrap()),
                        )
                    };
                    let p = [xy(0), xy(1), xy(2)];
                    let mut candidates = Vec::new();
                    for i in 0..3 {
                        let (a, b) = match i {
                            0 => (1, 2),
                            1 => (0, 2),
                            _ => (0, 1),
                        };
                        if (p[i].0 == p[a].0 && p[i].1 == p[b].1)
                            || (p[i].0 == p[b].0 && p[i].1 == p[a].1)
                        {
                            candidates.push(i);
                        }
                    }
                    if candidates.len() == 1 {
                        candidates[0]
                    } else {
                        1
                    }
                }
            };
            let (pi, qi) = match corner {
                0 => (1, 2),
                1 => (0, 2),
                _ => (0, 1),
            };
            let (p, q, c) = (v(rect, stride, pi), v(rect, stride, qi), v(rect, stride, corner));
            let mut fourth = v(rect, stride, 0).to_vec();
            for attr in attributes.iter().filter(|a| a.buffer == 0) {
                let at = attr.offset as usize;
                if at + attr.format.byte_width() as usize > stride {
                    continue;
                }
                match attr.format {
                    VertexFormat::Float32
                    | VertexFormat::Float32x2
                    | VertexFormat::Float32x3
                    | VertexFormat::Float32x4 => {
                        for comp in 0..attr.format.components() as usize {
                            let o = at + comp * 4;
                            let rd = |b: &[u8]| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
                            fourth[o..o + 4]
                                .copy_from_slice(&(rd(p) + rd(q) - rd(c)).to_le_bytes());
                        }
                    }
                    VertexFormat::Uint32
                    | VertexFormat::Uint32x2
                    | VertexFormat::Uint32x3
                    | VertexFormat::Uint32x4 => {
                        for comp in 0..attr.format.components() as usize {
                            let o = at + comp * 4;
                            let rd = |b: &[u8]| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
                            let value = rd(p).wrapping_add(rd(q)).wrapping_sub(rd(c));
                            fourth[o..o + 4].copy_from_slice(&value.to_le_bytes());
                        }
                    }
                    VertexFormat::Unorm8x4
                    | VertexFormat::Uint8x4
                    | VertexFormat::Snorm8x4
                    | VertexFormat::Sint8x4 => {
                        for comp in 0..4 {
                            let o = at + comp;
                            fourth[o] = match attr.format {
                                VertexFormat::Unorm8x4 => {
                                    (i32::from(p[o]) + i32::from(q[o]) - i32::from(c[o]))
                                        .clamp(0, 255) as u8
                                }
                                VertexFormat::Snorm8x4 => {
                                    let s = |b: u8| {
                                        if b >= 128 {
                                            i32::from(b) - 256
                                        } else {
                                            i32::from(b)
                                        }
                                    };
                                    (s(p[o]) + s(q[o]) - s(c[o])).clamp(-128, 127) as u8
                                }
                                _ => p[o].wrapping_add(q[o]).wrapping_sub(c[o]),
                            };
                        }
                    }
                }
            }
            for src in [v(rect, stride, 0), v(rect, stride, 1), v(rect, stride, 2), v(rect, stride, 0), v(rect, stride, 2)] {
                out.extend_from_slice(src);
            }
            out.extend_from_slice(&fourth);
        }
        Some(out)
    }

    // Deterministic xorshift64* so failures reproduce.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }
    const FORMATS: [VertexFormat; 12] = [
        VertexFormat::Float32,
        VertexFormat::Float32x2,
        VertexFormat::Float32x3,
        VertexFormat::Float32x4,
        VertexFormat::Uint32,
        VertexFormat::Uint32x2,
        VertexFormat::Uint32x3,
        VertexFormat::Uint32x4,
        VertexFormat::Unorm8x4,
        VertexFormat::Uint8x4,
        VertexFormat::Snorm8x4,
        VertexFormat::Sint8x4,
    ];
    // Float bit patterns that stress equality and the recomputation:
    // signed zero, infinities, a NaN payload and a subnormal.
    const POOL: [u32; 9] = [
        0.0f32.to_bits(),
        (-0.0f32).to_bits(),
        1.0f32.to_bits(),
        (-1.0f32).to_bits(),
        2.0f32.to_bits(),
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        0x7fc0_0001,
        1,
    ];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for trial in 0..80 {
        let stride = [16usize, 20, 24, 32, 36, 48][rng.below(6)];
        let rects = 1 + rng.below(5);
        let attr_count = if trial == 79 { 20 } else { rng.below(7) };
        let mut attrs = Vec::new();
        for _ in 0..attr_count {
            let offset_pool = [0u32, 4, 8, 12, 16, 20, 24, 28];
            attrs.push(VertexAttribute {
                vgpr: rng.below(4) as u8,
                buffer: if rng.below(4) == 0 { 1 } else { 0 },
                offset: offset_pool[rng.below(offset_pool.len())],
                format: FORMATS[rng.below(FORMATS.len())],
            });
        }
        let mut staged = vec![0u8; rects * 3 * stride];
        for chunk in staged.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next().to_le_bytes()[..chunk.len()]);
        }
        // Drive the corner detector: rewrite the detecting attribute's
        // x/y (when present) from structured patterns per rectangle.
        let position_at = attrs
            .iter()
            .find(|a| {
                a.buffer == 0
                    && matches!(
                        a.format,
                        VertexFormat::Float32x2 | VertexFormat::Float32x3 | VertexFormat::Float32x4
                    )
                    && (a.offset as usize) + 8 <= stride
            })
            .map(|a| a.offset as usize);
        if let Some(at) = position_at {
            for r in 0..rects {
                let corners: [(u32, u32); 4] = {
                    let (x0, x1) = (POOL[rng.below(POOL.len())], POOL[rng.below(POOL.len())]);
                    let (y0, y1) = (POOL[rng.below(POOL.len())], POOL[rng.below(POOL.len())]);
                    [(x0, y0), (x0, y1), (x1, y1), (x1, y0)]
                };
                let chosen: [u32; 3] = match rng.below(4) {
                    // Three corners of a rectangle, shuffled below.
                    0 => [0, 1, 2],
                    // All three identical (degenerate).
                    1 => [0, 0, 0],
                    // Two identical plus the opposite corner.
                    2 => [1, 1, 3],
                    // Pool draws, rarely sharing x or y.
                    _ => [
                        rng.below(POOL.len()) as u32,
                        rng.below(POOL.len()) as u32,
                        rng.below(POOL.len()) as u32,
                    ],
                };
                let mut order = [0usize, 1, 2];
                for i in (1..3).rev() {
                    let j = rng.below(i + 1);
                    order.swap(i, j);
                }
                for (slot, &pick) in order.iter().enumerate() {
                    let (xb, yb) = if pick < 4 && chosen[slot] < 4 {
                        corners[chosen[slot] as usize]
                    } else {
                        (POOL[rng.below(POOL.len())], POOL[rng.below(POOL.len())])
                    };
                    let base = (r * 3 + slot) * stride + at;
                    staged[base..base + 4].copy_from_slice(&xb.to_le_bytes());
                    staged[base + 4..base + 8].copy_from_slice(&yb.to_le_bytes());
                }
            }
        }
        let len = if trial % 11 == 10 {
            // Occasionally truncate to a rejected shape.
            rng.below(staged.len())
        } else {
            staged.len()
        };
        assert_eq!(
            GraphicsContext::expand_rect_vertices(&staged[..len], stride, &attrs),
            reference(&staged[..len], stride, &attrs),
            "trial {trial} stride {stride}"
        );
    }
    // Rejected shapes stay rejected in both.
    assert_eq!(
        GraphicsContext::expand_rect_vertices(&[], 0, &[]),
        reference(&[], 0, &[])
    );
}
