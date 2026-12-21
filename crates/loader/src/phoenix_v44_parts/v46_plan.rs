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
    // PHOENIX_XBOX_IMMEDIATE_SAMPLER: root-kind-4 sampler whose four
    // SQ_IMG_SAMP words are immediate movs in the shader code, proven at
    // this sampler SGPR quad by phoenix_immediate_sampler_words.
    Immediate { words: [u32; 4] },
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
        max_aniso_ratio_log2: words[5].clamp(1, 16).ilog2().min(4),
    };
    // The Metal static-sampler authority must represent the same record:
    // it is the conversion the native pipeline's sampler descriptor comes
    // from and it refuses fields Metal cannot hold (comparison/reduction
    // filters, a read custom border colour, a nonzero LOD bias).
    xenora_metal::resources::StaticSamplerDesc::from_words(*words)
        .and_then(|sampler| sampler.to_texture_sampler_desc())
        .map_err(|_| GraphicsError::Unsupported("V46 sampler contract"))?;
    phoenix_v46_validate_sampler(&desc)?;
    Ok(desc)
}

/// PHOENIX_XBOX_IMMEDIATE_SAMPLER: decode the public SQ_IMG_SAMP_WORD0-3
/// layout. Word 0: address modes x/y/z (bits 0-2/3-5/6-8), max anisotropy
/// ratio log2 (bits 9-11; anisotropy = 1 << min(code, 4), codes 5-7 clamp
/// to 16 — the native reference port beta `encode_gfx10_words`) and reduction
/// (29-30; 1 = minimum, 2 = maximum). Word 1: min/max LOD (bits 0-11/
/// 12-23, unsigned 4.8). Word 2: LOD bias (bits 0-13, signed 5.8),
/// mag/min filters (20-21/22-23: point, linear, aniso point, aniso
/// linear) and mip filter (26-27: none, point, linear). Word 3: border
/// colour (30-31: transparent black, opaque black, opaque white,
/// custom). The comparison function field (word 0 bits 12-14) belongs to
/// the sampling instruction, not the sampler, and is not decoded.
/// Validation stays with the caller (phoenix_v46_validate_sampler).
fn phoenix_v46_immediate_sampler(words: &[u32; 4]) -> Result<SamplerDesc, GraphicsError> {
    let bits = |word: u32, at: u32, n: u32| (word >> at) & ((1 << n) - 1);
    // Console address modes 0..7: wrap, mirror, clamp, mirror-once, and
    // the half-border variants collapsing to their nearest D3D12 modes;
    // 6 is border.
    let address = |m: u32| match m {
        0 => D3D12_TEXTURE_ADDRESS_MODE_WRAP,
        1 => D3D12_TEXTURE_ADDRESS_MODE_MIRROR,
        2 => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        3 => D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        4 => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        5 => D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
        6 => D3D12_TEXTURE_ADDRESS_MODE_BORDER,
        _ => D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
    };
    let (mag, min, mip) = (
        bits(words[2], 20, 2),
        bits(words[2], 22, 2),
        bits(words[2], 26, 2),
    );
    let reduction = match bits(words[0], 29, 2) {
        1 => 2,
        2 => 3,
        _ => 0,
    };
    let filter = if mag >= 2 || min >= 2 {
        0x54 | u32::from(mip == 2)
    } else {
        (min & 1) << 4 | (mag & 1) << 2 | u32::from(mip == 2)
    } | reduction << 7;
    let lod = |v: u32| v as f32 / 256.0;
    let (min_lod, max_lod) = if mip == 0 {
        (0.0, 0.0)
    } else {
        (lod(bits(words[1], 0, 12)), lod(bits(words[1], 12, 12)))
    };
    let address_u = address(bits(words[0], 0, 3));
    let address_v = address(bits(words[0], 3, 3));
    let address_w = address(bits(words[0], 6, 3));
    let border = bits(words[3], 30, 2);
    if border == 3
        && [address_u, address_v, address_w].contains(&D3D12_TEXTURE_ADDRESS_MODE_BORDER)
    {
        return Err(GraphicsError::Unsupported(
            "V46 immediate sampler custom border colour",
        ));
    }
    Ok(SamplerDesc {
        filter,
        address_u,
        address_v,
        address_w,
        mip_lod_bias: ((bits(words[2], 0, 14) << 18) as i32 >> 18) as f32 / 256.0,
        min_lod,
        max_lod,
        // Custom (3) with no border axis is never read; representable
        // colours only, matching phoenix_v46_static_sampler.
        border_color: match border {
            1 => [0., 0., 0., 1.],
            2 => [1., 1., 1., 1.],
            _ => [0., 0., 0., 0.],
        },
        max_aniso_ratio_log2: bits(words[0], 9, 3),
    })
}
/// Loud, capped trace of one proven immediate-sampler quad. The splash
/// PS (slot86 capture 721, `phoenix-52185-721-PS-slot86.rdna`) materializes
/// s[0:3] as `s_movk_i32 s0, 0x400` (0xb0000400 at 0x4c), `s_mov_b32 s1,
/// 0x00c00000` (0x50), `s_mov_b32 s2, 0x18f00000` (0x58) and `s_mov_b32 s3,
/// 0` (0x60), then samples with sampler field 0 (second MIMG dword
/// 0x00010b02 at 0x6c). Decoding those words gives wrap/wrap/wrap,
/// mag/min filter 3/3 with mip 2 (filter 0x55), anisotropy ratio code 2
/// (x4), bias 0 and max LOD 12.0. Logging the raw words and decoded
/// fields here makes the sampler state diagnosable from the run log.
fn phoenix_v46_immediate_sampler_trace(
    register: u32,
    root_slot: u8,
    sampler_sgpr: u8,
    words: &[u32; 4],
    desc: Option<&SamplerDesc>,
    detail: &str,
) {
    static TRACE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if TRACE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
        let decoded = match desc {
            Some(d) => format!(
                "filter=0x{:x} address=[{},{},{}] mip_lod_bias={} min_lod={} max_lod={} border_color={:?} max_aniso_ratio_log2={} anisotropy={}",
                d.filter,
                d.address_u,
                d.address_v,
                d.address_w,
                d.mip_lod_bias,
                d.min_lod,
                d.max_lod,
                d.border_color,
                d.max_aniso_ratio_log2,
                if d.filter & 0x7f == 0x55 {
                    1u32 << d.max_aniso_ratio_log2.min(4)
                } else {
                    1
                }
            ),
            None => "undecoded".to_string(),
        };
        eprintln!(
            "[PHOENIX-XBOX-IMMEDIATE-SAMPLER-PROBE] register={register} root_slot={root_slot} sampler_sgpr={sampler_sgpr} words=[0x{:08x},0x{:08x},0x{:08x},0x{:08x}] decoded={decoded} {detail}",
            words[0], words[1], words[2], words[3]
        );
    }
}

fn phoenix_v46_validate_sampler(s: &SamplerDesc) -> Result<(), GraphicsError> {
    // D3D12 basic point/linear set plus anisotropic-linear (0x55),
    // mirroring the metal StaticSamplerDesc precedent; the anisotropy
    // ratio is ignored on non-anisotropic filters.
    if !matches!(s.filter & 0x7f, 0 | 1 | 4 | 5 | 16 | 17 | 20 | 21 | 0x55)
        || s.filter & !0x1ff != 0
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
    immediate_samplers: &[(u8, [u32; 4])],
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
                match matches.next() {
                    Some((index, words)) => {
                        if matches.next().is_some() {
                            return Err(phoenix_v61_invalid());
                        }
                        phoenix_v46_static_sampler(words)?;
                        PhoenixV46SamplerSource::Static {
                            index,
                            register: words[10],
                            space: words[11],
                        }
                    }
                    None => {
                        // PHOENIX_XBOX_IMMEDIATE_SAMPLER: Xbox root-kind-4
                        // samplers are immediate samplers whose four
                        // SQ_IMG_SAMP words are `s_mov_b32` immediates in
                        // the shader code at this sampler quad, proven by
                        // phoenix_immediate_sampler_words. Decode them for
                        // real; validation refuses what the host cannot
                        // represent.
                        let probe = std::env::var_os("XENORA_XBOX_DEFAULT_SAMPLER_PROBE")
                            .is_some_and(|v| v != "0");
                        let immediate_words = immediate_samplers
                            .iter()
                            .find(|(s, _)| *s == sampler)
                            .map(|(_, words)| *words);
                        if let Some(words) = immediate_words {
                            match phoenix_v46_immediate_sampler(&words) {
                                Ok(desc) => match phoenix_v46_validate_sampler(&desc) {
                                    Ok(()) => {
                                        if probe {
                                            phoenix_v46_immediate_sampler_trace(
                                                samp.register,
                                                samp.root_slot,
                                                sampler,
                                                &words,
                                                Some(&desc),
                                                "validated; binding immediate sampler",
                                            );
                                        }
                                        PhoenixV46SamplerSource::Immediate { words }
                                    }
                                    Err(e) => {
                                        // Proven immediate words the host
                                        // sampler contract cannot represent
                                        // yet (e.g. the splash anisotropic
                                        // filter 0x55): refuse by default;
                                        // under the explicit probe env, bind
                                        // the probe state loudly instead of
                                        // losing the draw. The raw words are
                                        // logged either way (capped) so the
                                        // next run yields them.
                                        let detail = if probe {
                                            format!(
                                                "immediate sampler refused validation ({e:?}); binding point/clamp probe"
                                            )
                                        } else {
                                            format!(
                                                "immediate sampler refused validation ({e:?}); probe off, refusing draw"
                                            )
                                        };
                                        phoenix_v46_immediate_sampler_trace(
                                            samp.register,
                                            samp.root_slot,
                                            sampler,
                                            &words,
                                            Some(&desc),
                                            &detail,
                                        );
                                        if !probe {
                                            return Err(e);
                                        }
                                        PhoenixV46SamplerSource::LoadOnly
                                    }
                                },
                                Err(e) => {
                                    let detail = if probe {
                                        format!(
                                            "immediate sampler decode refused ({e:?}); binding point/clamp probe"
                                        )
                                    } else {
                                        format!(
                                            "immediate sampler decode refused ({e:?}); probe off, refusing draw"
                                        )
                                    };
                                    phoenix_v46_immediate_sampler_trace(
                                        samp.register,
                                        samp.root_slot,
                                        sampler,
                                        &words,
                                        None,
                                        &detail,
                                    );
                                    if !probe {
                                        return Err(e);
                                    }
                                    PhoenixV46SamplerSource::LoadOnly
                                }
                            }
                        } else if probe {
                            // PHOENIX_XBOX_IMMEDIATE_SAMPLER_PROBE: env-gated
                            // fallback binding the canonical point/clamp
                            // state (the LoadOnly resolution) so a sampled
                            // draw is not refused for sampler provenance
                            // alone. Off by default: refusal is preserved.
                            static PROBE_COUNT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if PROBE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                < 64
                            {
                                eprintln!(
                                    "[PHOENIX-XBOX-IMMEDIATE-SAMPLER-PROBE] register={} root_slot={} sampler_sgpr={} no RTS0 static sampler and no proven immediate words for this quad (proven_immediate={immediate_samplers:?}); binding point/clamp probe",
                                    samp.register, samp.root_slot, sampler
                                );
                            }
                            PhoenixV46SamplerSource::LoadOnly
                        } else {
                            return Err(phoenix_v61_invalid());
                        }
                    }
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


#[cfg(test)]
#[test]
fn static_sampler_plan_agrees_with_metal_authority() {
    // The observed RTS0 record: point/clamp, s0 space 0, pixel-visible.
    let words = [0, 3, 3, 3, 0, 1, 8, 0, 0, 0, 0, 0, 5];
    let desc = phoenix_v46_static_sampler(&words).unwrap();
    assert_eq!(desc.filter, 0);
    assert_eq!((desc.address_u, desc.address_v, desc.address_w), (3, 3, 3));
    // 0xd5 is the comparison-anisotropic filter: the loader's own field
    // check alone would admit it (0x55 is a known base), so the Metal
    // authority is what refuses the unrepresentable reduction type.
    let mut comparison = words;
    comparison[0] = 0xd5;
    assert!(phoenix_v46_static_sampler(&comparison).is_err());
}
