#[cfg(test)]
#[test]
fn phoenix_v51_volatile_table_exact_identity() {
    let mut ranges = [Rts0Range {
        kind: 2,
        count: 2,
        register: 7,
        space: 1,
        flags: 1,
        offset: 0,
    }];
    assert_eq!(phoenix_v44_cbv_slot(&ranges, 1, 8).unwrap(), 1);
    assert!(phoenix_v44_cbv_slot(&ranges, 1, 7).is_err());
    ranges[0].flags = 2;
    assert!(phoenix_v44_cbv_slot(&ranges, 1, 8).is_err());
}

// PHOENIX_V61_PACKED_TABLE: public heap slots are not native descriptor DWORDs.
// Test both established per-kind scaling and a contiguous mixed-width layout.
// Accept only a unique slot/register/space identity; never substitute a different
// resource just because it occupies a nearby slot. The packed fallback is opt-in.
fn phoenix_v61_table_slot(
    ranges: &[Rts0Range],
    native_dw: u32,
    register: u32,
    kind: u32,
) -> Result<u32, GraphicsError> {
    let offsets = RootSignature::table_offsets(ranges)?;
    let width = match kind {
        0 => 8,
        2 | 3 => 4,
        _ => return Err(GraphicsError::InvalidDescriptor),
    };
    let mut candidates = std::collections::BTreeSet::<(u32, u32)>::new();
    let packed = std::env::var_os("XENORA_PHOENIX_V61_PACKED_TABLE").is_some_and(|v| v == "1");
    let mut ordered: Vec<_> = ranges.iter().zip(offsets.iter().copied()).collect();
    ordered.sort_by_key(|(_, slot)| *slot);
    let mut cursor_slot = 0u32;
    let mut cursor_dw = 0u32;
    let mut packed_valid = packed;
    let mut packed_candidates = std::collections::BTreeSet::new();
    for (r, slot) in ordered {
        let end = slot
            .checked_add(r.count)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if r.kind == kind && matches!(r.flags, 0 | 1) {
            if let Some(delta) = register.checked_sub(r.register).filter(|d| *d < r.count) {
                let target = slot
                    .checked_add(delta)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if native_dw % width == 0 && native_dw / width == target {
                    candidates.insert((target, r.space));
                }
                // PHOENIX_V62_ROOT_CONTRACT: alternate padded native slots.
                if std::env::var_os("XENORA_PHOENIX_V62_PADDED_TABLE").is_some_and(|v| v == "1")
                    && native_dw % 8 == 0
                    && native_dw / 8 == target
                {
                    candidates.insert((target, r.space));
                }
                if packed_valid
                    && slot == cursor_slot
                    && cursor_dw.checked_add(
                        delta
                            .checked_mul(width)
                            .ok_or(GraphicsError::InvalidDescriptor)?,
                    ) == Some(native_dw)
                {
                    packed_candidates.insert((target, r.space));
                }
            }
        }
        // Unknown descriptor widths, gaps or aliases invalidate the packed
        // interpretation. The legacy candidate is still independently checked.
        if slot != cursor_slot {
            packed_valid = false;
        }
        let w = match r.kind {
            0 => 8,
            2 | 3 => 4,
            _ => {
                packed_valid = false;
                0
            }
        };
        cursor_dw = cursor_dw
            .checked_add(
                r.count
                    .checked_mul(w)
                    .ok_or(GraphicsError::InvalidDescriptor)?,
            )
            .ok_or(GraphicsError::InvalidDescriptor)?;
        cursor_slot = end;
    }
    if packed_valid {
        candidates.extend(packed_candidates);
    }
    if candidates.len() != 1 {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
            eprintln!(
                "[PHOENIX-V61-TABLE-MISMATCH] kind={kind} reg={register} native_dw={native_dw} candidates={candidates:?} ranges={ranges:?}"
            );
        }
        return Err(GraphicsError::InvalidDescriptor);
    }
    let (slot, space) = *candidates.iter().next().unwrap();
    if native_dw % width != 0 || native_dw / width != slot {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
            eprintln!(
                "[PHOENIX-V61-PACKED-TABLE] kind={kind} reg={register} space={space} native_dw={native_dw} public_slot={slot}"
            );
        }
    }
    Ok(slot)
}

fn phoenix_v61_layout_slot(
    layout: &RootSignature,
    parameter: usize,
    dw: u32,
    register: u32,
    kind: u32,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    phoenix_v61_table_slot(ranges, dw, register, kind)
}

// Report actual rejection site without changing its admission requirements.
#[track_caller]
fn phoenix_v61_invalid() -> GraphicsError {
    let site = std::panic::Location::caller();
    static SITES: std::sync::Mutex<std::collections::BTreeSet<u32>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Ok(mut sites) = SITES.lock() {
        if sites.insert(site.line()) {
            eprintln!("[PHOENIX-V61-INVALID] {}:{}", site.file(), site.line());
        }
    }
    GraphicsError::InvalidDescriptor
}

/// V88: like [`phoenix_v61_invalid`], but for the many bare
/// `InvalidDescriptor` sites in the stage planner that carry no message at
/// all. Record 80 measured 661 `InvalidDescriptor` PSO refusals with no
/// stated cause; this names the site plus the layout facts needed to judge
/// it, without changing which pipelines are admitted.
fn phoenix_v88_invalid(site: &str, detail: String) -> GraphicsError {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        let key = format!("{site} {detail}");
        if let Ok(mut seen) = SEEN.lock()
            && seen.len() < 128
            && seen.insert(key.clone())
        {
            eprintln!("[PHOENIX-V88-INVALID] {key}");
        }
    }
    GraphicsError::InvalidDescriptor
}

fn phoenix_v61_context(
    label: &str,
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    e: GraphicsError,
) -> GraphicsError {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 96 {
        eprintln!(
            "[PHOENIX-V61-REJECT] path={label} stage={} error={e:?} roots={:?} used={:?} layout={:?}",
            record.slot, record.roots, record.used, layout.model.parameters
        );
    }
    e
}

#[cfg(test)]
#[test]
fn phoenix_v61_legacy_slot_identity() {
    let ranges = [
        Rts0Range {
            kind: 0,
            count: 2,
            register: 4,
            space: 1,
            flags: 0,
            offset: 0,
        },
        Rts0Range {
            kind: 2,
            count: 1,
            register: 7,
            space: 1,
            flags: 0,
            offset: u32::MAX,
        },
    ];
    assert_eq!(phoenix_v61_table_slot(&ranges, 8, 5, 0).unwrap(), 1);
    assert!(phoenix_v61_table_slot(&ranges, 8, 99, 0).is_err());
    assert_eq!(phoenix_v61_table_slot(&ranges, 8, 7, 2).unwrap(), 2);
}

fn phoenix_v62_root_contract(
    root: GraphicsHandle,
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    let key = format!(
        "root_handle={} stage={} roots={:?} used={:?} parameters={:?} static_samplers={:?}",
        root.to_u64(),
        record.slot,
        record.roots,
        record.used,
        layout.model.parameters,
        layout.model.static_samplers
    );
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 128 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V62-ROOT-CONTRACT] {key}");
        }
    }
}

fn phoenix_v63_stage_error(
    stage: &str,
    r: &crate::cci::NativeRecordCensus,
    e: GraphicsError,
) -> GraphicsError {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let key = format!(
        "stage={stage} error={e:?} roots={:?} used={:?}",
        r.roots, r.used
    );
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 160 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V63-STAGE-REJECT] {key}");
        }
    }
    e
}

// PHOENIX_V64_NATIVE_TABLES: native table metadata specifies a byte
// displacement, not a public D3D register-range index. Only numeric stages
// opt in. Actual descriptor type, device, bounds and resource state are
// checked against the current heap by the existing draw-time path.
/// PHOENIX_V66_DYNAMIC_SMEM: on by default; `XENORA_PHOENIX_V66_DYNAMIC_SMEM=0` restores V65 rejection.
fn phoenix_v66_dynamic_smem_enabled() -> bool {
    !std::env::var_os("XENORA_PHOENIX_V66_DYNAMIC_SMEM").is_some_and(|v| v == "0")
}

#[cfg(test)]
thread_local! {static PHOENIX_V64_TEST_ENABLED:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
fn phoenix_v64_enabled() -> bool {
    // Tests opt in per thread instead of mutating the process environment.
    #[cfg(test)]
    if PHOENIX_V64_TEST_ENABLED.with(|c| c.get()) {
        return true;
    }
    std::env::var_os("XENORA_PHOENIX_V64_NATIVE_TABLES").is_some_and(|v| v == "1")
}
fn phoenix_v64_native_slot(
    layout: &RootSignature,
    parameter: usize,
    dw: u32,
    visibility: u32,
    sampler: bool,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if parameter >= 64 || (p.visibility != 0 && u32::from(p.visibility) != visibility) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    if ranges.is_empty()
        || !ranges.iter().all(|r| {
            if sampler {
                r.kind == 3
            } else {
                matches!(r.kind, 0 | 1 | 2)
            }
        })
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    // View descriptors occupy 32 guest bytes; sampler descriptors occupy 16
    // native bytes but are represented as logical slots by Xenora's handles.
    let width = if sampler { 4 } else { 8 };
    if dw % width != 0 {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let slot = dw / width;
    // Do not limit to the *declared table range*; the actual bound heap's
    // capacity is checked by resolve_binding at draw time. Still bound the
    // logical slot using the runtime's own supported heap capacity.
    if slot >= MAX_DESCRIPTORS_PER_HEAP {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(slot)
}
fn phoenix_v64_validate_slot(
    layout: &RootSignature,
    parameter: usize,
    slot: u32,
    visibility: u32,
    sampler: bool,
) -> Result<(), GraphicsError> {
    if !phoenix_v64_enabled() {
        return Err(GraphicsError::Unsupported("V64 native table path disabled"));
    }
    let dw = slot
        .checked_mul(if sampler { 4 } else { 8 })
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if phoenix_v64_native_slot(layout, parameter, dw, visibility, sampler)? != slot {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(())
}
fn phoenix_v64_trace(stage: &str, u: &crate::cci::NativeUsedBinding, slot: u32) {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_none() {
        return;
    }
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let key = format!(
        "stage={stage} root={} native_dw={} slot={slot} kind={} register={} sgpr={}",
        u.root_slot, u.table_offset_dwords, u.kind, u.register, u.user_data
    );
    if let Ok(mut seen) = SEEN.lock() {
        if seen.len() < 256 && seen.insert(key.clone()) {
            eprintln!("[PHOENIX-V64-NATIVE-TABLE] {key}");
        }
    }
}
fn phoenix_v64_draw_error(stage: &str, e: GraphicsError) -> GraphicsError {
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let key = format!("{stage}: {e:?}");
        if let Ok(mut seen) = SEEN.lock() {
            if seen.len() < 128 && seen.insert(key.clone()) {
                eprintln!("[PHOENIX-V64-DRAW-REJECT] {key}");
            }
        }
    }
    e
}
#[cfg(test)]
#[test]
fn phoenix_v64_native_offsets_respect_heap_kind_and_root_visibility() {
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 1,
                binding: Binding::Table(vec![
                    Rts0Range {
                        kind: 0,
                        count: 1,
                        register: 2,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                    Rts0Range {
                        kind: 2,
                        count: 1,
                        register: 0,
                        space: 1,
                        flags: 1,
                        offset: u32::MAX,
                    },
                ]),
            },
            Rts0Parameter {
                visibility: 5,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 3,
                    count: 1,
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
    assert_eq!(phoenix_v64_native_slot(layout, 0, 16, 1, false).unwrap(), 2);
    assert_eq!(phoenix_v64_native_slot(layout, 0, 24, 1, false).unwrap(), 3);
    assert!(phoenix_v64_native_slot(layout, 0, 4, 1, false).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, 16, 5, false).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, 16, 1, true).is_err());
    assert!(phoenix_v64_native_slot(layout, 0, u32::MAX, 1, false).is_err());
    assert_eq!(phoenix_v64_native_slot(layout, 1, 4, 5, true).unwrap(), 1);
}

// PHOENIX_V66_DYNAMIC_DESCRIPTORS
#[cfg(test)]
const PHOENIX_V66_TEST_PROGRAM: [u32; 9] = [
    0x8f0e8502, // s_lshl_b32 s14, s2, 5
    0xf4080108, 0x1c000020, // s_load_dwordx4 s[4:7], s[16:17], s14 offset:0x20
    0xbf8cc07f, // s_waitcnt lgkmcnt(0)
    0xf4280202, 0xfa000040, // s_buffer_load_dwordx4 s[8:11], s[4:7], 0x40
    0xbf8cc07f, 0xbf810000, 0xbf9f0000,
];

#[cfg(test)]
fn phoenix_v66_test_layout(g: &mut GraphicsContext, dev: GraphicsHandle) -> GraphicsHandle {
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Constants {
                    register: 0,
                    space: 0,
                    count: 4,
                },
            },
            Rts0Parameter {
                visibility: 0,
                binding: Binding::Table(vec![Rts0Range {
                    kind: 2,
                    count: 8,
                    register: 0,
                    space: 0,
                    flags: 0,
                    offset: 0,
                }]),
            },
        ],
    };
    g.create_com_root_signature_model(dev, model).unwrap()
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_descriptor_stage_contract() {
    use crate::cci::{NativeRecordCensus, NativeRootBinding, NativeUsedBinding};
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let dev = g.create_device().unwrap();
    let h = phoenix_v66_test_layout(&mut g, dev);
    let layout = &g.root_signatures[&h];
    let code: Vec<u8> = PHOENIX_V66_TEST_PROGRAM
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let r = NativeRecordCensus {
        slot: "VS",
        code_offset: 0,
        code_size: code.len(),
        wave32: false,
        root_count: 2,
        resource_count: 1,
        vgprs: 8,
        roots: vec![
            NativeRootBinding {
                kind: 0,
                table_offset_dwords: 0,
                words: 1,
                register: 0,
                user_data: 2,
                root_slot: 0,
            },
            NativeRootBinding {
                kind: 3,
                table_offset_dwords: 0,
                words: 2,
                register: 0,
                user_data: 16,
                root_slot: 1,
            },
        ],
        used: vec![NativeUsedBinding {
            kind: 2,
            root_kind: 3,
            table_offset_dwords: 0,
            register: 0,
            stride: 0,
            descriptor_words: 4,
            user_data: 16,
            root_slot: 1,
        }],
    };
    let extent = xenora_shader::phoenix_v47_graphics_extent(&code).unwrap();
    let (relocated, record, dynamic, origins) = phoenix_v50_relocate_stage(extent, &r).unwrap();
    assert_eq!(dynamic.len(), 1);
    // The SMEM instruction became a typed transfer; the guest index stays.
    assert_eq!(
        &relocated[4..12],
        &[0xbf808204u32, 0xbf800008]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>()[..]
    ); // second word: dynamic code 8+seq0
    let mut next = 1;
    let mut bindings = Vec::new();
    let abi = GraphicsContext::phoenix_v66_stage(
        &relocated,
        &record,
        layout,
        &GraphicsAbi::default(),
        &mut next,
        &mut bindings,
        &dynamic,
        &origins,
    )
    .unwrap();
    let b = bindings
        .iter()
        .find(|b| matches!(b.source, PhoenixV44Source::NativeTableCbvDynamic { .. }))
        .unwrap();
    let PhoenixV44Source::NativeTableCbvDynamic {
        parameter,
        offset,
        index,
        required_bytes,
    } = b.source
    else {
        unreachable!()
    };
    assert_eq!(
        (parameter, offset, required_bytes, b.bytes),
        (1, 0x20, 80, 65536)
    );
    let constant = abi.scalar_constants.iter().find(|c| c.sgpr == 2).unwrap();
    assert_eq!(
        index.steps()[0],
        xenora_shader::PhoenixV66Step::Uniform {
            slot: constant.slot,
            word: constant.word
        }
    );
    assert!(
        abi.scalar_buffers
            .iter()
            .any(|s| s.sgpr == 4 && s.slot == b.metal)
    );
    // An index that reads a register with no bound root constant is refused.
    let mut unbound = record.clone();
    unbound.roots[0].user_data = 3;
    assert!(
        GraphicsContext::phoenix_v66_stage(
            &relocated,
            &unbound,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new(),
            &dynamic,
            &origins
        )
        .is_err()
    );
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    assert!(
        GraphicsContext::phoenix_v66_stage(
            &relocated,
            &record,
            layout,
            &GraphicsAbi::default(),
            &mut 1,
            &mut Vec::new(),
            &dynamic,
            &origins
        )
        .is_err()
    );
}

