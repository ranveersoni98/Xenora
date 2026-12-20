// PHOENIX_V44_PLAN_CACHE: SHA-256 memoization of the pure planning half
// of phoenix_v44_create_numeric (extent, relocation, both stage plans,
// sample pairs/loads, texture plan). Planning reads only the supplied code
// slices, census records, the already-parsed root-signature model, the
// base ABI and the env opt-ins encoded in the key; it never reads guest
// memory or live descriptor contents (those resolve at draw time), so a
// content key is sound. Only successful plans are cached: planning errors
// keep their diagnostic side effects (phoenix_v70_diag totals) on every
// attempt. The explicit create (device/render-target gates, compile)
// still runs per attempt, so gate-versus-planning ordering is unchanged.
// Bounded: charged bytes (key + plan) with least-recently-used eviction,
// plus the entry cap as a secondary guard (mirrors
// `SLOT86_PIPELINE_CACHE` in pso.rs). The former stop-inserting entry cap bounded entries but
// not bytes: each entry pins a content digest plus both
// translated plans, so 4096 entries could retain multiple GiB.
const PHOENIX_V44_PLAN_CACHE_MAX: usize = 4096;
const PHOENIX_V44_PLAN_CACHE_BYTE_BUDGET: usize = crate::graphics::GRAPHICS_CACHE_LIMIT;
#[derive(Clone)]
struct PhoenixV44CachedPlan {
    vertex: Vec<u8>,
    pixel: Vec<u8>,
    vertex_abi: GraphicsAbi,
    pixel_abi: GraphicsAbi,
    bindings: Vec<PhoenixV44Binding>,
    textures: Vec<PhoenixV44Texture>,
}
struct PhoenixV44PlanCache {
    map: crate::graphics::Lru<Vec<u8>, (usize, PhoenixV44CachedPlan)>,
    /// Summed charged bytes of all entries (key + plan); maintained on
    /// every insert/replace/evict so the budget check is O(1).
    charge: crate::graphics::GraphicsCacheCharge,
    bytes: usize,
}

static PHOENIX_V44_PLAN_CACHE: std::sync::Mutex<PhoenixV44PlanCache> =
    std::sync::Mutex::new(PhoenixV44PlanCache {
        map: crate::graphics::Lru::new(),
        charge: crate::graphics::GraphicsCacheCharge::new(),
        bytes: 0,
    });

fn phoenix_v44_plan_cache_entry_bytes(key: &[u8], plan: &PhoenixV44CachedPlan) -> usize {
    key.len()
        .saturating_add(plan.vertex.len())
        .saturating_add(plan.pixel.len())
        .saturating_add(std::mem::size_of_val(plan.bindings.as_slice()))
        .saturating_add(std::mem::size_of_val(plan.textures.as_slice()))
        .saturating_add(std::mem::size_of_val(&plan.vertex_abi))
        .saturating_add(std::mem::size_of_val(&plan.pixel_abi))
        .saturating_add(plan.vertex_abi.indexed_cbvs.len())
        .saturating_add(plan.pixel_abi.indexed_cbvs.len())
}

fn phoenix_v44_plan_cache_get(key: &[u8]) -> Option<PhoenixV44CachedPlan> {
    match PHOENIX_V44_PLAN_CACHE.lock() {
        Ok(mut cache) => cache.map.get(key).map(|(_, plan)| plan.clone()),
        Err(_) => None,
    }
}
fn phoenix_v44_plan_cache_put(key: Vec<u8>, plan: PhoenixV44CachedPlan) {
    let entry_bytes = phoenix_v44_plan_cache_entry_bytes(&key, &plan);
    // An entry that alone exceeds the budget is never cached; its
    // caller still gets the freshly planned result, as on a miss.
    if entry_bytes > PHOENIX_V44_PLAN_CACHE_BYTE_BUDGET {
        return;
    }
    if let Ok(mut cache) = PHOENIX_V44_PLAN_CACHE.lock() {
        if let Some((old_bytes, _)) = cache.map.remove(&key) {
            cache.bytes = cache.bytes.saturating_sub(old_bytes);
        }
        loop {
            let next = cache.bytes.saturating_add(entry_bytes);
            if cache.map.len() < PHOENIX_V44_PLAN_CACHE_MAX && cache.charge.resize(next) {
                break;
            }
            let Some((_, (evicted_bytes, _))) = cache.map.pop_lru() else {
                cache.charge.resize(0);
                return;
            };
            cache.bytes -= evicted_bytes;
        }
        cache.map.insert(key, (entry_bytes, plan));
        cache.bytes = cache.bytes.saturating_add(entry_bytes);
    }
}
fn phoenix_v44_cache_u32(key: &mut Vec<u8>, value: u32) {
    key.extend_from_slice(&value.to_le_bytes());
}
fn phoenix_v44_cache_usize(key: &mut Vec<u8>, value: usize) {
    key.extend_from_slice(&(value as u64).to_le_bytes());
}
fn phoenix_v44_cache_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    phoenix_v44_cache_usize(key, bytes.len());
    key.extend_from_slice(bytes);
}
fn phoenix_v44_cache_bool(key: &mut Vec<u8>, value: bool) {
    key.push(u8::from(value));
}
fn phoenix_v44_cache_record(key: &mut Vec<u8>, record: &crate::cci::NativeRecordCensus) {
    phoenix_v44_cache_bytes(key, record.slot.as_bytes());
    phoenix_v44_cache_usize(key, record.code_offset);
    phoenix_v44_cache_usize(key, record.code_size);
    phoenix_v44_cache_bool(key, record.wave32);
    phoenix_v44_cache_u32(key, record.root_count);
    phoenix_v44_cache_u32(key, record.resource_count);
    phoenix_v44_cache_usize(key, record.roots.len());
    for r in &record.roots {
        phoenix_v44_cache_u32(key, r.kind);
        phoenix_v44_cache_u32(key, r.table_offset_dwords);
        phoenix_v44_cache_u32(key, r.words);
        phoenix_v44_cache_u32(key, r.register);
        key.push(r.user_data);
        key.push(r.root_slot);
    }
    phoenix_v44_cache_usize(key, record.used.len());
    for u in &record.used {
        key.push(u.kind);
        key.push(u.root_kind);
        phoenix_v44_cache_u32(key, u.table_offset_dwords);
        phoenix_v44_cache_u32(key, u.register);
        phoenix_v44_cache_u32(key, u.stride);
        key.push(u.descriptor_words);
        key.push(u.user_data);
        key.push(u.root_slot);
    }
    phoenix_v44_cache_u32(key, record.vgprs);
}
fn phoenix_v44_cache_abi(key: &mut Vec<u8>, abi: &GraphicsAbi) {
    use xenora_shader::{InputRate, VertexFormat};
    phoenix_v44_cache_usize(key, abi.vertex_buffers.len());
    for b in &abi.vertex_buffers {
        key.push(b.slot);
        phoenix_v44_cache_u32(key, b.stride);
        key.push(match b.step_rate {
            InputRate::PerVertex => 0,
            InputRate::PerInstance => 1,
        });
    }
    phoenix_v44_cache_usize(key, abi.vertex_attributes.len());
    for a in &abi.vertex_attributes {
        key.push(a.vgpr);
        key.push(a.buffer);
        phoenix_v44_cache_u32(key, a.offset);
        key.push(match a.format {
            VertexFormat::Float32 => 0,
            VertexFormat::Float32x2 => 1,
            VertexFormat::Float32x3 => 2,
            VertexFormat::Float32x4 => 3,
            VertexFormat::Uint32 => 4,
            VertexFormat::Uint32x2 => 5,
            VertexFormat::Uint32x3 => 6,
            VertexFormat::Uint32x4 => 7,
            VertexFormat::Unorm8x4 => 8,
            VertexFormat::Uint8x4 => 9,
            VertexFormat::Snorm8x4 => 10,
            VertexFormat::Sint8x4 => 11,
        });
    }
    phoenix_v44_cache_usize(key, abi.constant_buffers.len());
    for c in &abi.constant_buffers {
        key.push(c.slot);
        phoenix_v44_cache_u32(key, c.size);
    }
    phoenix_v44_cache_usize(key, abi.scalar_constants.len());
    for c in &abi.scalar_constants {
        key.push(c.sgpr);
        key.push(c.slot);
        phoenix_v44_cache_u32(key, c.word);
    }
    phoenix_v44_cache_usize(key, abi.scalar_buffers.len());
    for b in &abi.scalar_buffers {
        key.push(b.sgpr);
        key.push(b.slot);
    }
    phoenix_v44_cache_bytes(key, &abi.indexed_cbvs);
    phoenix_v44_cache_usize(key, abi.texture_bindings.len());
    for t in &abi.texture_bindings {
        key.push(t.resource);
        key.push(t.sampler);
        key.push(t.texture);
        key.push(t.sampler_index);
    }
    phoenix_v44_cache_usize(key, abi.descriptor_origin_slots.len());
    for &(a, b, c) in &abi.descriptor_origin_slots {
        key.push(a);
        key.push(b);
        key.push(c);
    }
}
fn phoenix_v44_cache_layout(key: &mut Vec<u8>, layout: &RootSignature) {
    key.extend_from_slice(&layout.device.to_u64().to_le_bytes());
    phoenix_v44_cache_u32(key, layout.model.version);
    phoenix_v44_cache_u32(key, layout.model.flags);
    phoenix_v44_cache_usize(key, layout.model.parameters.len());
    for p in &layout.model.parameters {
        phoenix_v44_cache_u32(key, p.visibility);
        match &p.binding {
            Binding::Table(ranges) => {
                key.push(0);
                phoenix_v44_cache_usize(key, ranges.len());
                for r in ranges {
                    phoenix_v44_cache_u32(key, r.kind);
                    phoenix_v44_cache_u32(key, r.count);
                    phoenix_v44_cache_u32(key, r.register);
                    phoenix_v44_cache_u32(key, r.space);
                    phoenix_v44_cache_u32(key, r.flags);
                    phoenix_v44_cache_u32(key, r.offset);
                }
            }
            Binding::Constants {
                register,
                space,
                count,
            } => {
                key.push(1);
                phoenix_v44_cache_u32(key, *register);
                phoenix_v44_cache_u32(key, *space);
                phoenix_v44_cache_u32(key, *count);
            }
            Binding::Descriptor {
                kind,
                register,
                space,
                flags,
            } => {
                key.push(2);
                phoenix_v44_cache_u32(key, *kind);
                phoenix_v44_cache_u32(key, *register);
                phoenix_v44_cache_u32(key, *space);
                phoenix_v44_cache_u32(key, *flags);
            }
        }
    }
    phoenix_v44_cache_usize(key, layout.model.static_samplers.len());
    for sampler in &layout.model.static_samplers {
        for word in sampler {
            phoenix_v44_cache_u32(key, *word);
        }
    }
    for slot in [&layout.srv, &layout.sampler] {
        match slot {
            None => key.push(0),
            Some(RequiredBinding::Table {
                parameter,
                descriptor_offset,
            }) => {
                key.push(1);
                phoenix_v44_cache_usize(key, *parameter);
                phoenix_v44_cache_u32(key, *descriptor_offset);
            }
            Some(RequiredBinding::RootDescriptor { parameter }) => {
                key.push(2);
                phoenix_v44_cache_usize(key, *parameter);
            }
            Some(RequiredBinding::StaticSampler { index }) => {
                key.push(3);
                phoenix_v44_cache_usize(key, *index);
            }
        }
    }
}
fn phoenix_v44_plan_cache_key(
    vertex: &[u8],
    pixel: &[u8],
    vs: &crate::cci::NativeRecordCensus,
    ps: &crate::cci::NativeRecordCensus,
    layout: &RootSignature,
    base_abi: &GraphicsAbi,
) -> Vec<u8> {
    let mut key = Vec::new();
    // Planning opt-ins that change acceptance or the plan itself. The
    // logging-only XENORA_SLOT86_TRACE switch is deliberately excluded.
    phoenix_v44_cache_bool(&mut key, phoenix_v64_enabled());
    phoenix_v44_cache_bool(&mut key, phoenix_v66_dynamic_smem_enabled());
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V60_CBV_STRIDE16").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V61_PACKED_TABLE").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V62_PADDED_TABLE").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bool(
        &mut key,
        std::env::var_os("XENORA_PHOENIX_V63_INTERP_M0").is_some_and(|v| v == "1"),
    );
    phoenix_v44_cache_bytes(&mut key, vertex);
    phoenix_v44_cache_bytes(&mut key, pixel);
    phoenix_v44_cache_record(&mut key, vs);
    phoenix_v44_cache_record(&mut key, ps);
    phoenix_v44_cache_layout(&mut key, layout);
    phoenix_v44_cache_abi(&mut key, base_abi);
    crate::graphics::graphics_cache_digest(&key)
}
