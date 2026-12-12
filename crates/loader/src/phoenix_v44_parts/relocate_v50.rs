// PHOENIX_V50_SHADER_RESOURCE_RECOVERY
fn phoenix_v50_relocate_stage(
    code: &[u8],
    record: &crate::cci::NativeRecordCensus,
) -> Result<
    (
        Vec<u8>,
        crate::cci::NativeRecordCensus,
        Vec<xenora_shader::PhoenixV66DynamicTransfer>,
        Vec<Option<u8>>,
    ),
    GraphicsError,
> {
    let mut ids = Vec::new();
    let mut origins = Vec::new();
    // PHOENIX_V70_DESC_LIFETIME: origin index per used record (None when the
    // record is not a kind-3 descriptor-table origin), encoded in timed tags.
    let mut origin_of_used: Vec<Option<u8>> = vec![None; record.used.len()];
    // PHOENIX_V57_COMPACT_ROOT: use actual metadata, not a guessed address.
    let mut compact_roots = Vec::new();
    for (i, u) in record.used.iter().enumerate() {
        if !matches!(u.root_kind, 3 | 5) || !matches!(u.kind, 0 | 1 | 2) {
            continue;
        }
        let r = phoenix_v46_matching_root(record, u)?;
        if !matches!(r.words, 1 | 2) || !matches!(u.descriptor_words, 4 | 8) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let offset = u
            .table_offset_dwords
            .checked_mul(4)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        origin_of_used[i] = Some(origins.len() as u8);
        ids.push(i);
        origins.push(xenora_shader::PhoenixV50DescriptorOrigin {
            base: r.user_data,
            byte_offset: offset,
            words: u.descriptor_words,
        });
        if r.words == 1 && !compact_roots.contains(&r.user_data) {
            compact_roots.push(r.user_data);
        }
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static TRACE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                eprintln!(
                    "[PHOENIX-V57-ROOT-META] stage={} sgpr={} root_words={} table_dw={} descriptor_words={}",
                    record.slot, r.user_data, r.words, u.table_offset_dwords, u.descriptor_words
                );
            }
        }
    }
    if compact_roots.iter().any(|&r| {
        record
            .roots
            .iter()
            .any(|p| matches!(p.kind, 3 | 5) && p.user_data == r && p.words != 1)
    }) {
        return Err(GraphicsError::InvalidDescriptor);
    }
    // PHOENIX_V66_DYNAMIC_DESCRIPTORS: prove dynamic table loads on the
    // original stream, before V58 rewrites any static transfer.
    let table_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| matches!(r.kind, 3 | 5) && matches!(r.words, 1 | 2))
        .map(|r| r.user_data)
        .collect();
    let compact_table_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| matches!(r.kind, 3 | 5) && r.words == 1)
        .map(|r| r.user_data)
        .collect();
    let mut dynamic =
        xenora_shader::phoenix_v66_dynamic_table_loads(code, &table_roots, &compact_table_roots)
            .map_err(|e| {
                GraphicsError::BackendError(format!("V66 {} dynamic descriptor: {e}", record.slot))
            })?;
    // PHOENIX_V70_DYNAMIC_SAMPLER: guest pixel shaders select sampler
    // descriptors dynamically through a compact one-word kind-6 root
    // (`s_mov_b32 sX, sRoot; s_mov_b32 sX+1, 0; s_load_dwordx4 …, s[X:X+1],
    // sIdx`). The same provenance proof applies; the loader partitions
    // these transfers by root kind below and resolves them from the
    // sampler heap at draw time instead of the CBV/SRV heap.
    let sampler_roots: Vec<u8> = record
        .roots
        .iter()
        .filter(|r| r.kind == 6 && matches!(r.words, 1 | 2))
        .map(|r| r.user_data)
        .collect();
    if !sampler_roots.is_empty() {
        let sampler_compact: Vec<u8> = record
            .roots
            .iter()
            .filter(|r| r.kind == 6 && r.words == 1)
            .map(|r| r.user_data)
            .collect();
        let extra =
            xenora_shader::phoenix_v66_dynamic_table_loads(code, &sampler_roots, &sampler_compact)
                .map_err(|e| {
                    GraphicsError::BackendError(format!(
                        "V70 {} dynamic sampler descriptor: {e}",
                        record.slot
                    ))
                })?;
        for t in extra {
            if !dynamic.iter().any(|d| d.at == t.at) {
                dynamic.push(t);
            }
        }
    }
    let (mut code,map)=/* PHOENIX_V58_DESCRIPTOR_LIFETIME */ xenora_shader::phoenix_v58_descriptor_origins(code,&origins,&compact_roots).map_err(|e|GraphicsError::BackendError(format!("V50 {} descriptor materialization: {e}",record.slot)))?;
    let mut relocated = record.clone();
    for (j, dst) in map.into_iter().enumerate() {
        let Some(dst) = dst else {
            continue;
        };
        let i = ids[j];
        let u = &record.used[i];
        let mut matches = record.roots.iter().enumerate().filter(|(_, r)| {
            r.kind == u32::from(u.root_kind)
                && r.root_slot == u.root_slot
                && r.register == u.register
                && r.table_offset_dwords == u.table_offset_dwords
                && r.user_data == u.user_data
        });
        let (index, _) = matches.next().ok_or(GraphicsError::InvalidDescriptor)?;
        if matches.next().is_some() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        relocated.roots[index].user_data = dst;
        relocated.used[i].user_data = dst;
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V50-RESOURCE] stage={} root={} register={} table_dw={} descriptor_sgpr={dst}",
                record.slot, u.root_slot, u.register, u.table_offset_dwords
            );
        }
    }
    let dynamic =
        xenora_shader::phoenix_v66_apply_dynamic_transfers(&mut code, &dynamic).map_err(|e| {
            GraphicsError::BackendError(format!("V66 {} dynamic descriptor: {e}", record.slot))
        })?;
    Ok((code, relocated, dynamic, origin_of_used))
}

