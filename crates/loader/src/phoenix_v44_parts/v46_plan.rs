// PHOENIX_V46_FIRST_DRAW_RECOVERY: typed sampled resources. Only numeric
// records that name exactly the descriptor SGPR used by a decoded instruction
// are admitted here. A table pointer is not itself an image or sampler quad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoenixV46SamplerSource {
    Table {
        parameter: usize,
        offset: u32,
        register: u32,
        space: u32,
    },
    Static {
        index: usize,
        register: u32,
        space: u32,
    },
    NativeTable {
        parameter: usize,
        offset: u32,
    },
    // PHOENIX_V70_DYNAMIC_SAMPLER: descriptor selected by a proven scalar
    // index program evaluated from live root constants at draw time.
    DynamicTable {
        parameter: usize,
        offset: u32,
        index: xenora_shader::PhoenixV66Index,
    },
    // PHOENIX_V70_IMAGE_LOAD: texel-load-only texture; no sampler consumer
    // exists, so draw resolution supplies the canonical point/clamp state
    // for the (unused) Metal sampler slot instead of a heap descriptor.
    LoadOnly,
}

/// One proven dynamic sampler transfer, bound for the texture plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV70DynamicSampler {
    pub dst: u8,
    pub parameter: usize,
    pub offset: u32,
    pub index: xenora_shader::PhoenixV66Index,
}

/// One proven dynamic SRV transfer, bound for the texture plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV70DynamicSrv {
    pub dst: u8,
    pub parameter: usize,
    pub offset: u32,
    pub index: xenora_shader::PhoenixV66Index,
}

/// Partition proven dynamic transfers by the kind of their entry root:
/// kind-3 table roots and kind-5 resource-heap roots split by transfer
/// width (4 dwords keep the existing CBV path, 8 dwords become dynamic SRV
/// descriptors); kind-6 compact roots become dynamic sampler descriptors.
/// Any other root kind, and any other width for a kind-3/5 root, is
/// rejected.
///
/// Kind 5 is the 32-bit CBV/SRV/UAV heap-address root (SM 6.6 dynamic
/// resources): descriptors the shader selects are loaded from it exactly
/// as from a kind-3 table root, at a byte offset the proven index supplies.
/// Xenora has treated kind-5 roots like kind-3 table roots since the
/// guest-proven VS compact-CBV fix (relocation origins, the dynamic
/// probe's root list, stage pass 1/2 and the dynamic CBV loop all admit
/// `3 | 5`); this partition was the one consumer that still rejected
/// them. Admission here cannot by itself produce a wrong binding: the
/// stage still requires the root's slot to name a descriptor-table
/// parameter, and draw-time resolution checks the resolved descriptor's
/// actual kind (CBV for the 4-dword form, SRV for the 8-dword form)
/// before any bytes are read.
fn phoenix_v70_partition_dynamic(
    record: &crate::cci::NativeRecordCensus,
    transfers: &[xenora_shader::PhoenixV66DynamicTransfer],
) -> Result<
    (
        Vec<xenora_shader::PhoenixV66DynamicTransfer>,
        Vec<PhoenixV70DynamicSampler>,
        Vec<PhoenixV70DynamicSrv>,
    ),
    GraphicsError,
> {
    let mut cbv = Vec::new();
    let mut samplers = Vec::new();
    let mut srvs = Vec::new();
    for t in transfers {
        let mut roots = record.roots.iter().filter(|r| r.user_data == t.root);
        let root = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
        if roots.next().is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        match root.kind {
            3 | 5 => match t.dwords {
                4 => cbv.push(*t),
                8 => srvs.push(PhoenixV70DynamicSrv {
                    dst: t.dst,
                    parameter: usize::from(root.root_slot),
                    offset: t.offset,
                    index: t.index,
                }),
                w => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V70 dynamic descriptor root kind={} dwords={w} sgpr={} root_slot={} words={}",
                        root.kind, t.root, root.root_slot, root.words
                    )));
                }
            },
            6 => {
                if t.dwords != 4 {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V70 dynamic sampler descriptor dwords={} sgpr={} root_slot={} words={}",
                        t.dwords, t.root, root.root_slot, root.words
                    )));
                }
                samplers.push(PhoenixV70DynamicSampler {
                    dst: t.dst,
                    parameter: usize::from(root.root_slot),
                    offset: t.offset,
                    index: t.index,
                })
            }
            k => {
                return Err(phoenix_v44_unsupported(&format!(
                    "V70 dynamic descriptor root kind={k} dwords={} sgpr={} root_slot={} register={} words={}",
                    t.dwords, t.root, root.root_slot, root.register, root.words
                )));
            }
        }
    }
    Ok((cbv, samplers, srvs))
}

fn phoenix_v46_table_space(
    layout: &RootSignature,
    parameter: usize,
    offset: u32,
    register: u32,
    kind: u32,
    visibility: u32,
) -> Result<u32, GraphicsError> {
    let p = layout
        .model
        .parameters
        .get(parameter)
        .ok_or(GraphicsError::InvalidDescriptor)?;
    if p.visibility != 0 && p.visibility != visibility {
        return Err(GraphicsError::InvalidDescriptor);
    }
    let Binding::Table(ranges) = &p.binding else {
        return Err(GraphicsError::InvalidDescriptor);
    };
    let offsets = RootSignature::table_offsets(ranges)?;
    let mut found = None;
    for (r, base) in ranges.iter().zip(offsets) {
        if r.kind != kind || r.flags & !1 != 0 {
            continue;
        }
        if let Some(delta) = offset.checked_sub(base) {
            if delta < r.count && r.register.checked_add(delta) == Some(register) {
                if found.replace(r.space).is_some() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
        }
    }
    found.ok_or(GraphicsError::InvalidDescriptor)
}

fn phoenix_v46_matching_root<'a>(
    record: &'a crate::cci::NativeRecordCensus,
    u: &crate::cci::NativeUsedBinding,
) -> Result<&'a crate::cci::NativeRootBinding, GraphicsError> {
    let mut roots = record.roots.iter().filter(|r| {
        r.kind == u32::from(u.root_kind)
            && r.root_slot == u.root_slot
            && r.register == u.register
            && r.table_offset_dwords == u.table_offset_dwords
            && r.user_data == u.user_data
    });
    let root = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
    if roots.next().is_some() {
        return Err(GraphicsError::InvalidDescriptor);
    }
    Ok(root)
}

fn phoenix_v46_static_sampler(words: &[u32; 13]) -> Result<SamplerDesc, GraphicsError> {
    // Public D3D12_STATIC_SAMPLER_DESC, not a private sampler bitstream.
    let desc = SamplerDesc {
        filter: words[0],
        address_u: words[1],
        address_v: words[2],
        address_w: words[3],
        mip_lod_bias: f32::from_bits(words[4]),
        min_lod: f32::from_bits(words[8]),
        max_lod: f32::from_bits(words[9]),
        border_color: match words[7] {
            0 => [0., 0., 0., 0.],
            1 => [0., 0., 0., 1.],
            2 => [1.; 4],
            _ => return Err(GraphicsError::InvalidDescriptor),
        },
    };
    phoenix_v46_validate_sampler(&desc)?;
    Ok(desc)
}
fn phoenix_v46_validate_sampler(s: &SamplerDesc) -> Result<(), GraphicsError> {
    // Ordinary non-comparison, non-anisotropic point/linear filters only.
    if s.filter & !0x15 != 0
        || s.mip_lod_bias != 0.
        || s.min_lod != 0.
        || s.max_lod.is_nan()
        || s.max_lod < 0.
        || ![s.address_u, s.address_v, s.address_w]
            .iter()
            .all(|x| (1..=5).contains(x))
        || ([s.address_u, s.address_v, s.address_w].contains(&4)
            && !s.border_color_is_representable())
    {
        return Err(GraphicsError::Unsupported("V46 sampler contract"));
    }
    Ok(())
}

/// Resolve every SRV used-record behind a decoded resource SGPR, in used
/// order. PHOENIX_V70_DESC_LIFETIME: one quad may be rematerialized with
/// several origins sequentially (timed tags rebind it), so uniqueness is
/// per-origin, not per-SGPR. Returns (used index, origin index, source).
fn phoenix_v46_srv_sources(
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    resource: u8,
    origin_of_used: &[Option<u8>],
) -> Result<Vec<(usize, Option<u8>, PhoenixV44Source)>, GraphicsError> {
    let mut out = Vec::new();
    for (si, srv) in record.used.iter().enumerate().filter(|(_, u)| {
        u.kind == 0 && u.root_kind == 3 && u.user_data == resource && u.descriptor_words == 8
    }) {
        let sr = phoenix_v46_matching_root(record, srv)?;
        if !matches!(sr.words, 1 | 2) {
            return Err(phoenix_v61_invalid());
        }
        let parameter = usize::from(srv.root_slot);
        let native = phoenix_v64_enabled();
        let offset = if native {
            phoenix_v64_native_slot(layout, parameter, srv.table_offset_dwords, 5, false)?
        } else {
            phoenix_v61_layout_slot(layout, parameter, srv.table_offset_dwords, srv.register, 0)?
        };
        let source = if native {
            phoenix_v64_trace(record.slot, srv, offset);
            PhoenixV44Source::NativeTableSrv { parameter, offset }
        } else {
            let space = phoenix_v46_table_space(layout, parameter, offset, srv.register, 0, 5)?;
            PhoenixV44Source::TableSrv {
                parameter,
                register: srv.register,
                space,
                offset,
                kind: 0,
                dimension: 4,
            }
        };
        out.push((si, origin_of_used.get(si).copied().flatten(), source));
    }
    if out.is_empty() {
        return Err(phoenix_v44_unsupported(
            "V46 no unique image descriptor SGPR provenance",
        ));
    }
    Ok(out)
}

fn phoenix_v46_texture_plan(
    record: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    pairs: &[(u8, u8)],
    dynamic_samplers: &[PhoenixV70DynamicSampler],
    dynamic_srvs: &[PhoenixV70DynamicSrv],
    load_resources: &[u8],
    origin_of_used: &[Option<u8>],
) -> Result<
    (
        Vec<xenora_shader::TextureBinding>,
        Vec<PhoenixV44Texture>,
        Vec<(u8, u8, u8)>,
    ),
    GraphicsError,
> {
    if pairs.len() > 16
        || (!pairs.is_empty() && record.slot != "PS")
        || (!load_resources.is_empty() && record.slot != "PS")
    {
        return Err(GraphicsError::Unsupported("V46 sample stage/count"));
    }
    let mut abi = Vec::new();
    let mut plans = Vec::new();
    let mut origin_slots: Vec<(u8, u8, u8)> = Vec::new();
    let mut bound_origins: std::collections::BTreeSet<(u8, Option<u8>)> =
        std::collections::BTreeSet::new();
    let mut identities = std::collections::BTreeSet::new();
    let mut used_dynamic = std::collections::BTreeSet::new();
    let mut used_dynamic_srvs = std::collections::BTreeSet::new();
    for &(resource, sampler) in pairs {
        if resource % 4 != 0
            || sampler % 4 != 0
            || u16::from(resource) + 8 > 106
            || u16::from(sampler) + 4 > 106
            || (u16::from(resource) < u16::from(sampler) + 4
                && u16::from(sampler) < u16::from(resource) + 8)
        {
            return Err(phoenix_v61_invalid());
        }
        let native = phoenix_v64_enabled();
        // PHOENIX_V70_DYNAMIC_SRV: a proven 8-dword dynamic transfer into
        // this resource SGPR takes precedence over the static SRV origin.
        let dynamic_srv = dynamic_srvs
            .iter()
            .position(|d| d.dst == resource)
            .map(|di| {
                used_dynamic_srvs.insert(di);
                dynamic_srvs[di]
            });
        // Static origins are still validated and consumed when a matching
        // kind-0 used record exists; a purely dynamic resource may have none.
        let origins = if dynamic_srv.is_some()
            && !record.used.iter().any(|u| {
                u.kind == 0
                    && u.root_kind == 3
                    && u.user_data == resource
                    && u.descriptor_words == 8
            }) {
            Vec::new()
        } else {
            phoenix_v46_srv_sources(record, layout, resource, origin_of_used)?
        };
        // PHOENIX_V70_DYNAMIC_SAMPLER: a proven dynamic transfer into this
        // sampler SGPR takes precedence; no static used record exists for it.
        let sampler_source = if let Some(di) =
            dynamic_samplers.iter().position(|d| d.dst == sampler)
        {
            let d = dynamic_samplers[di];
            // Mutually exclusive arms can load the same sampler into the
            // same quad. Only identical bound expressions share a slot.
            for (i, candidate) in dynamic_samplers.iter().enumerate() {
                if candidate == &d {
                    used_dynamic.insert(i);
                }
            }
            identities.insert(usize::MAX - di);
            PhoenixV46SamplerSource::DynamicTable {
                parameter: d.parameter,
                offset: d.offset,
                index: d.index,
            }
        } else {
            let mut samplers = record.used.iter().enumerate().filter(|(_, u)| {
                u.kind == 1
                    && matches!(u.root_kind, 3 | 4)
                    && u.user_data == sampler
                    && u.descriptor_words == 4
            });
            let (mi, samp) = samplers.next().ok_or_else(|| {
                phoenix_v44_unsupported("V46 no unique sampler descriptor SGPR provenance")
            })?;
            if samplers.next().is_some() {
                return Err(phoenix_v61_invalid());
            }
            let mr = phoenix_v46_matching_root(record, samp)?;
            let static_source = if samp.root_kind == 3 {
                if !matches!(mr.words, 1 | 2) {
                    return Err(phoenix_v61_invalid());
                }
                let parameter = usize::from(samp.root_slot);
                let offset = if native {
                    phoenix_v64_native_slot(layout, parameter, samp.table_offset_dwords, 5, true)?
                } else {
                    phoenix_v61_layout_slot(
                        layout,
                        parameter,
                        samp.table_offset_dwords,
                        samp.register,
                        3,
                    )?
                };
                if native {
                    phoenix_v64_trace(record.slot, samp, offset);
                    PhoenixV46SamplerSource::NativeTable { parameter, offset }
                } else {
                    let space =
                        phoenix_v46_table_space(layout, parameter, offset, samp.register, 3, 5)?;
                    PhoenixV46SamplerSource::Table {
                        parameter,
                        offset,
                        register: samp.register,
                        space,
                    }
                }
            } else {
                if mr.words != 0 || samp.table_offset_dwords != 0 {
                    return Err(phoenix_v61_invalid());
                }
                let mut matches = layout
                    .model
                    .static_samplers
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w[10] == samp.register && matches!(w[12], 0 | 5));
                let (index, words) = matches.next().ok_or_else(|| phoenix_v61_invalid())?;
                if matches.next().is_some() {
                    return Err(phoenix_v61_invalid());
                }
                phoenix_v46_static_sampler(words)?;
                PhoenixV46SamplerSource::Static {
                    index,
                    register: words[10],
                    space: words[11],
                }
            };
            identities.insert(mi);
            static_source
        };
        if let Some(d) = dynamic_srv {
            // Consume the matching kind-0 used identity, but create no
            // static-origin slot: exactly one dynamic texture slot is bound.
            bound_origins.insert((resource, None));
            for (si, oi, _) in &origins {
                identities.insert(*si);
                bound_origins.insert((resource, *oi));
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source: PhoenixV44Source::NativeTableSrvDynamic {
                    parameter: d.parameter,
                    offset: d.offset,
                    index: d.index,
                },
                sampler_source,
            });
            continue;
        }
        // PHOENIX_V70_DESC_LIFETIME: one texture slot per materialized SRV
        // origin for this resource SGPR (timed tags rebind between them);
        // the pair's sampler slot is shared across those origins.
        let mut sampler_slot: Option<u8> = None;
        for (si, oi, source) in &origins {
            identities.insert(*si);
            bound_origins.insert((resource, *oi));
            let slot = abi.len() as u8;
            let ss = *sampler_slot.get_or_insert(slot);
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler,
                texture: slot,
                sampler_index: ss,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: ss,
                visibility: 5,
                source: *source,
                sampler_source,
            });
            if let Some(code) = oi {
                origin_slots.push((resource, *code, slot));
            }
        }
    }
    // PHOENIX_V70_IMAGE_LOAD: texel-load resources get a texture binding
    // with no sampler consumer. A resource already bound for sampling
    // reuses that slot; the SRV identity is consumed either way.
    for &resource in load_resources {
        if resource % 4 != 0 || u16::from(resource) + 8 > 106 {
            return Err(phoenix_v61_invalid());
        }
        if let Some(di) = dynamic_srvs.iter().position(|d| d.dst == resource) {
            let d = dynamic_srvs[di];
            used_dynamic_srvs.insert(di);
            if !bound_origins.insert((resource, None)) {
                continue;
            }
            if record.used.iter().any(|u| {
                u.kind == 0
                    && u.root_kind == 3
                    && u.user_data == resource
                    && u.descriptor_words == 8
            }) {
                for (si, _, _) in phoenix_v46_srv_sources(record, layout, resource, origin_of_used)?
                {
                    identities.insert(si);
                }
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler: 255,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source: PhoenixV44Source::NativeTableSrvDynamic {
                    parameter: d.parameter,
                    offset: d.offset,
                    index: d.index,
                },
                sampler_source: PhoenixV46SamplerSource::LoadOnly,
            });
            continue;
        }
        for (si, oi, source) in phoenix_v46_srv_sources(record, layout, resource, origin_of_used)? {
            identities.insert(si);
            if !bound_origins.insert((resource, oi)) {
                continue;
            }
            let slot = abi.len() as u8;
            abi.push(xenora_shader::TextureBinding {
                resource,
                sampler: 255,
                texture: slot,
                sampler_index: slot,
            });
            plans.push(PhoenixV44Texture {
                texture: slot,
                sampler: slot,
                visibility: 5,
                source,
                sampler_source: PhoenixV46SamplerSource::LoadOnly,
            });
            if let Some(code) = oi {
                origin_slots.push((resource, code, slot));
            }
        }
    }
    if used_dynamic.len() != dynamic_samplers.len() {
        return Err(phoenix_v44_unsupported(
            "V70 dynamic sampler descriptor has no matching sample instruction",
        ));
    }
    if used_dynamic_srvs.len() != dynamic_srvs.len() {
        return Err(phoenix_v44_unsupported(
            "V70 dynamic SRV descriptor has no matching sample instruction",
        ));
    }
    // Do not silently ignore a declared image/sampler not consumed by this plan.
    for (i, u) in record.used.iter().enumerate() {
        if (u.kind == 0 && u.root_kind == 3 || u.kind == 1 && matches!(u.root_kind, 3 | 4))
            && !identities.contains(&i)
        {
            return Err(phoenix_v44_unsupported(
                "V46 declared sampled resource has no matching decoded instruction",
            ));
        }
    }
    Ok((abi, plans, origin_slots))
}

