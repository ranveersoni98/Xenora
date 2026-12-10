// PHOENIX_FIRST_LIGHT_V15

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_FIRST_LIGHT_V19

// PHOENIX_FIRST_LIGHT_V20

// PHOENIX_FIRST_LIGHT_V21

// PHOENIX_FIRST_LIGHT_V22

// PHOENIX_FIRST_LIGHT_V23

// PHOENIX_FIRST_LIGHT_V27

// PHOENIX_FIRST_LIGHT_V28

// PHOENIX_FIRST_LIGHT_V29

// PHOENIX_FIRST_LIGHT_V33 cooperative service polling
// PHOENIX_V35_ORDERED_WAIT: the flag is not a comparison override.
fn phoenix_v35_wait_flags(is32: bool, op: u32, flags: u32, ordered: bool) -> bool {
    (1..=8).contains(&op) && (flags == 0 || (!is32 && flags == 1 && ordered))
}
// PHOENIX_V36_WAIT_FLAGS: the observed legitimate Wait64 call carries flags=1
// with comparison GREATER_EQUAL. The flag bit is unverified console state
// (evidence class U), so it is tolerated only where observed (Wait64, bit 0)
// and the predicate itself is never relaxed. Unknown flags and unknown
// comparisons still fail closed.
fn phoenix_v36_wait_flags(is32: bool, op: u32, flags: u32) -> bool {
    (1..=8).contains(&op) && (flags == 0 || (!is32 && flags == 1))
}
#[cfg(test)]
#[test]
fn phoenix_v36_wait_flag_contract() {
    for op in 1..=8 {
        assert!(phoenix_v36_wait_flags(false, op, 0));
        assert!(phoenix_v36_wait_flags(true, op, 0));
        // The observed Wait64 shape: flags=1 tolerated, predicate untouched.
        assert!(phoenix_v36_wait_flags(false, op, 1));
        // Wait32 keeps the strict rule; other flag values fail closed.
        assert!(!phoenix_v36_wait_flags(true, op, 1));
        assert!(!phoenix_v36_wait_flags(false, op, 2));
        assert!(!phoenix_v36_wait_flags(false, op, u32::MAX));
    }
    for op in [0, 9, u32::MAX] {
        assert!(!phoenix_v36_wait_flags(false, op, 0));
        assert!(!phoenix_v36_wait_flags(false, op, 1));
    }
}
#[cfg(test)]
#[test]
fn phoenix_v35_wait_flag_contract() {
    for op in 1..=8 {
        assert!(phoenix_v35_wait_flags(false, op, 0, false));
        assert!(phoenix_v35_wait_flags(true, op, 0, false));
        assert!(phoenix_v35_wait_flags(false, op, 1, true));
        assert!(!phoenix_v35_wait_flags(false, op, 1, false));
        assert!(!phoenix_v35_wait_flags(true, op, 1, true));
        assert!(!phoenix_v35_wait_flags(false, op, 2, true));
        assert!(!phoenix_v35_wait_flags(false, op, u32::MAX, true));
    }
    for op in [0, 9, u32::MAX] {
        assert!(!phoenix_v35_wait_flags(false, op, 0, true));
        assert!(!phoenix_v35_wait_flags(false, op, 1, true));
    }
}

#[cfg(test)]
#[test]
fn phoenix_v37_0_bgra_allocation() {
    let mut d = [0u8; 72];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (28, 0x10001),
        (32, 87),
        (36, 1),
        (48, 0x00300001),
        (64, 1),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(
        phoenix_v367_a8_allocation(&d, true),
        Some((16777216, 65536))
    );
    assert!(phoenix_v367_a8_allocation(&d, false).is_none());
    let mut raw = [0u8; 64];
    raw[..56].copy_from_slice(&d[..56]);
    let mut cv = [0u8; 20];
    cv[..4].copy_from_slice(&87u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&raw, &cv, 6),
        Some((16777216, false))
    );
    cv[..4].copy_from_slice(&65u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&raw, &cv, 6).is_none());
    d[64..68].copy_from_slice(&2u32.to_le_bytes());
    assert!(phoenix_v367_a8_allocation(&d, true).is_none());
}

// PHOENIX_V48_VERTEX_FETCH
fn phoenix_v48_semantic(memory: &GuestMemory, address: u64) -> Result<String, &'static str> {
    if address == 0 {
        return Err("V48 null input semantic");
    }
    let mut bytes = Vec::new();
    for i in 0..129u64 {
        let mut one = [0u8; 1];
        memory
            .read_bytes(
                address
                    .checked_add(i)
                    .ok_or("V48 semantic address overflow")?,
                &mut one,
            )
            .map_err(|_| "V48 semantic read")?;
        if one[0] == 0 {
            if bytes.is_empty() {
                return Err("V48 empty semantic");
            }
            return String::from_utf8(bytes)
                .map(|x| x.to_ascii_uppercase())
                .map_err(|_| "V48 semantic text");
        }
        if !one[0].is_ascii_alphanumeric() && one[0] != b'_' {
            return Err("V48 invalid semantic character");
        }
        bytes.push(one[0]);
    }
    Err("V48 semantic too long")
}

fn phoenix_v48_remap_fetch(
    abi: &xenora_shader::GraphicsAbi,
    elements: &[crate::graphics_pipeline::InputElement],
    names: &[String],
    fetched: &[crate::cci::PhoenixV48FetchInput],
) -> Result<xenora_shader::GraphicsAbi, &'static str> {
    if elements.is_empty()
        || elements.len() != names.len()
        || elements.len() != abi.vertex_attributes.len()
        || fetched.is_empty()
        || fetched.len() > elements.len()
    {
        return Err("V49 incomplete fetch/layout mapping");
    }
    let mut remapped = abi.clone();
    let mut seen = std::collections::BTreeSet::new();
    for f in fetched {
        let mut matches = elements
            .iter()
            .zip(names)
            .enumerate()
            .filter(|(_, (e, n))| {
                n.as_str() == f.semantic.as_str() && e.semantic_index == f.semantic_index
            });
        let (i, (e, _)) = matches
            .next()
            .ok_or("V48 fetch semantic absent in input layout")?;
        if matches.next().is_some() || !seen.insert(i) {
            return Err("V48 ambiguous fetch semantic");
        }
        let format = e.vertex_format().map_err(|_| "V48 fetch vertex format")?;
        let component_type = match e.format {
            3 | 7 | 17 | 30 | 42 => 1,
            32 => 2,
            2 | 6 | 16 | 28 | 31 | 41 => 3,
            _ => return Err("V48 fetch component format"),
        };
        let a = &mut remapped.vertex_attributes[i];
        if e.classification != 0
            || e.step_rate != 0
            || format.components() < f.components
            || f.component_type != component_type
            || a.format != format
            || u32::from(a.buffer) != e.slot
            || a.offset != e.offset
        {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V50-LAYOUT] semantic={}:{} layout_format={} layout_components={} shader_type={} shader_components={}",
                    f.semantic,
                    f.semantic_index,
                    e.format,
                    format.components(),
                    f.component_type,
                    f.components
                );
            }
            return Err("V48 fetch input type/layout mismatch");
        } // PHOENIX_V50_SHADER_RESOURCE_RECOVERY
        a.vgpr = f.vgpr;
    }
    // Remove unused shader inputs, but preserve the original stride of
    // every retained stream. Never compact the guest's vertex records.
    remapped.vertex_attributes = remapped
        .vertex_attributes
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| seen.contains(&i).then_some(a))
        .collect();
    let slots: std::collections::BTreeSet<u8> = remapped
        .vertex_attributes
        .iter()
        .map(|a| a.buffer)
        .collect();
    remapped.vertex_buffers.retain(|b| slots.contains(&b.slot));
    xenora_shader::validate_graphics_abi(&remapped).map_err(|_| "V49 remapped graphics ABI")?;
    Ok(remapped)
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_mapping_uses_real_semantics() {
    use crate::{cci::PhoenixV48FetchInput, graphics_pipeline::InputElement};
    use xenora_shader::{GraphicsAbi, InputRate, VertexAttribute, VertexBuffer, VertexFormat};
    let elements = [
        InputElement {
            semantic_index: 0,
            format: 16,
            slot: 0,
            offset: 0,
            classification: 0,
            step_rate: 0,
        },
        InputElement {
            semantic_index: 0,
            format: 28,
            slot: 0,
            offset: 8,
            classification: 0,
            step_rate: 0,
        },
    ];
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 12,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Float32x2,
            },
            VertexAttribute {
                vgpr: 2,
                buffer: 0,
                offset: 8,
                format: VertexFormat::Unorm8x4,
            },
        ],
        ..Default::default()
    };
    let names = [String::from("POSITION"), String::from("COLOR")];
    let plan = [
        PhoenixV48FetchInput {
            semantic: "COLOR".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 8,
            components: 4,
        },
        PhoenixV48FetchInput {
            semantic: "POSITION".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 2,
            components: 2,
        },
    ];
    let x = phoenix_v48_remap_fetch(&abi, &elements, &names, &plan).unwrap();
    assert_eq!(x.vertex_attributes[0].vgpr, 2);
    assert_eq!(x.vertex_attributes[1].vgpr, 8);
    let mut bad = plan.clone();
    bad[1].vgpr = 9;
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
    let mut bad = plan.clone();
    bad[1].semantic = "OTHER".into();
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
    let mut bad = plan.clone();
    bad[1].component_type = 1;
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
}

// PHOENIX_V49_SIGNATURE_RECOVERY
#[cfg(test)]
#[test]
fn phoenix_v49_unused_input_preserves_real_stride() {
    use crate::{cci::PhoenixV48FetchInput, graphics_pipeline::InputElement};
    use xenora_shader::{GraphicsAbi, InputRate, VertexAttribute, VertexBuffer, VertexFormat};
    let elem = |offset, format| InputElement {
        semantic_index: 0,
        format,
        slot: 0,
        offset,
        classification: 0,
        step_rate: 0,
    };
    let elements = [elem(0, 28), elem(4, 16), elem(12, 16)];
    let abi = GraphicsAbi {
        indexed_cbvs: Vec::new(),
        vertex_buffers: vec![VertexBuffer {
            slot: 0,
            stride: 20,
            step_rate: InputRate::PerVertex,
        }],
        vertex_attributes: vec![
            VertexAttribute {
                vgpr: 0,
                buffer: 0,
                offset: 0,
                format: VertexFormat::Unorm8x4,
            },
            VertexAttribute {
                vgpr: 4,
                buffer: 0,
                offset: 4,
                format: VertexFormat::Float32x2,
            },
            VertexAttribute {
                vgpr: 6,
                buffer: 0,
                offset: 12,
                format: VertexFormat::Float32x2,
            },
        ],
        ..Default::default()
    };
    let names = ["UNUSED".into(), "POSITION".into(), "TEXCOORD".into()];
    let plan = [
        PhoenixV48FetchInput {
            semantic: "TEXCOORD".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 8,
            components: 2,
        },
        PhoenixV48FetchInput {
            semantic: "POSITION".into(),
            semantic_index: 0,
            component_type: 3,
            vgpr: 4,
            components: 2,
        },
    ];
    let out = phoenix_v48_remap_fetch(&abi, &elements, &names, &plan).unwrap();
    assert_eq!(out.vertex_buffers[0].stride, 20);
    assert_eq!(out.vertex_attributes.len(), 2);
    assert_eq!(
        (
            out.vertex_attributes[0].offset,
            out.vertex_attributes[0].vgpr
        ),
        (4, 4)
    );
    assert_eq!(
        (
            out.vertex_attributes[1].offset,
            out.vertex_attributes[1].vgpr
        ),
        (12, 8)
    );
    let mut bad = plan.clone();
    bad[0].semantic = "MISSING".into();
    assert!(phoenix_v48_remap_fetch(&abi, &elements, &names, &bad).is_err());
}
