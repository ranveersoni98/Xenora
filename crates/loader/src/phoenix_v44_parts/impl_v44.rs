impl GraphicsContext {
    pub fn set_phoenix_v44_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(
                &[u8],
                &[u8],
                &GraphicsAbi,
                &GraphicsAbi,
                u32,
                u32,
                [u8; 8],
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV44Draw<'_>) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        self.set_phoenix_v44_attachment_backend(
            move |vs, ps, va, pa, attachments, depth| {
                let [(color, blend)] = attachments else {
                    return Err(GraphicsError::Unsupported("single-target compiler"));
                };
                compiler(vs, ps, va, pa, *color, depth, *blend)
            },
            move |draw| renderer(draw).map(|pixels| vec![pixels]),
        );
    }

    pub fn set_phoenix_v44_attachment_backend<C, R>(&mut self, compiler: C, renderer: R)
    where
        C: Fn(
                &[u8],
                &[u8],
                &GraphicsAbi,
                &GraphicsAbi,
                &[(u32, [u8; 8])],
                u32,
            ) -> Result<CompiledRdna2Pipeline, GraphicsError>
            + Send
            + Sync
            + 'static,
        R: Fn(&PhoenixV44Draw<'_>) -> Result<Vec<Vec<u8>>, GraphicsError> + Send + Sync + 'static,
    {
        self.phoenix_v44_compiler = Some(Arc::new(compiler));
        self.phoenix_v44_renderer = Some(Arc::new(renderer));
        self.backend_id = GraphicsBackendId::MetalNative;
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!("[PHOENIX-V46-BACKEND] explicit native compiler/renderer installed");
        }
    }

    // Derive only the established direct-pointer, literal-root and
    // descriptor-table-CBV contracts. Any other numeric root/used form is
    // rejected with the exact evidence, never guessed.
    #[cfg(test)]
    fn phoenix_v44_stage(
        code: &[u8],
        record: &crate::cci::NativeRecordCensus,
        layout: &RootSignature,
        base: &GraphicsAbi,
        next: &mut u8,
        bindings: &mut Vec<PhoenixV44Binding>,
    ) -> Result<GraphicsAbi, GraphicsError> {
        Self::phoenix_v66_stage(code, record, layout, base, next, bindings, &[], &[])
    }

    /// The V44 stage contract plus PHOENIX_V66 dynamic descriptor transfers
    /// proven by [`xenora_shader::phoenix_v66_dynamic_table_loads`].
    fn phoenix_v66_stage(
        code: &[u8],
        record: &crate::cci::NativeRecordCensus,
        layout: &RootSignature,
        base: &GraphicsAbi,
        next: &mut u8,
        bindings: &mut Vec<PhoenixV44Binding>,
        dynamic: &[xenora_shader::PhoenixV66DynamicTransfer],
        origin_of_used: &[Option<u8>],
    ) -> Result<GraphicsAbi, GraphicsError> {
        let visibility = match record.slot {
            "VS" => 1,
            "PS" => 5,
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        if record.roots.len() != record.root_count as usize
            || record.used.len() != record.resource_count as usize
            || record.roots.len() > 64
            || record.used.len() > 64
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // A descriptor-table stage legitimately performs `s_buffer_load` reads.
        // A stage that names no table root must still present raw pointer loads.
        let allow_descriptors = record.roots.iter().any(|r| matches!(r.kind, 3 | 5));
        let code = xenora_shader::phoenix_v33b_graphics_code(code, record.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let (mut extents, mut dynamic_roots) = xenora_shader::phoenix_v66_stage_pointers(
            code,
            allow_descriptors,
            phoenix_v66_dynamic_smem_enabled(),
        )
        .map_err(GraphicsError::Unsupported)?;
        // PHOENIX_V65_SCALAR_SSA: only the numeric native table path opts in.
        let (mut descriptor_loads, mut dynamic_cbvs) =
            xenora_shader::phoenix_v65_descriptor_contract(code, phoenix_v64_enabled())
                .map_err(GraphicsError::Unsupported)?;
        let mut indexed = xenora_shader::phoenix_v60_indexed_resources(code)
            .map_err(GraphicsError::Unsupported)?;
        let mut abi = base.clone();
        if visibility == 5 {
            abi.vertex_buffers.clear();
            abi.vertex_attributes.clear();
        }
        // Pass 1: literal-root constants and direct descriptor roots.
        for r in &record.roots {
            // Static-sampler records are not public root parameters.
            if matches!(r.kind, 4 | 6) {
                continue;
            }
            let parameter = usize::from(r.root_slot);
            let p = layout
                .model
                .parameters
                .get(parameter)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let (bytes, source) = match (&p.binding, r.kind) {
                (
                    Binding::Constants {
                        register,
                        space,
                        count,
                    },
                    0,
                ) if *register == r.register
                    && r.words > 0
                    && r.words <= 32
                    && r.table_offset_dwords
                        .checked_add(r.words)
                        .is_some_and(|end| end <= *count) =>
                {
                    if u32::from(r.user_data) + r.words > 106 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    (
                        r.words * 4,
                        PhoenixV44Source::Constants {
                            parameter,
                            register: *register,
                            space: *space,
                            first: r.table_offset_dwords,
                        },
                    )
                }
                (
                    Binding::Descriptor {
                        kind,
                        register,
                        space,
                        flags: 0,
                    },
                    1,
                ) if matches!(*kind, 2 | 3)
                    && *register == r.register
                    && r.words == 2
                    && r.table_offset_dwords == 0 =>
                {
                    let Some(bytes) = extents.remove(&r.user_data) else {
                        if record
                            .used
                            .iter()
                            .any(|u| u.root_slot == r.root_slot && u.register == r.register)
                        {
                            return Err(GraphicsError::Unsupported(
                                "V44 direct resource without static extent",
                            ));
                        }
                        continue;
                    };
                    let dynamic = dynamic_roots.remove(&r.user_data);
                    if dynamic && bytes != 65536 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    (
                        bytes,
                        PhoenixV44Source::Direct {
                            parameter,
                            register: *register,
                            space: *space,
                            kind: *kind,
                            dynamic,
                        },
                    )
                }
                // Table CBVs are derived once per used record, below.
                (Binding::Table(_), 3 | 5) => continue,
                // Sampler heaps carry no CBV; reject only when referenced.
                (_, 6) => continue,
                _ => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "root kind={} root_slot={} register={} words={} binding={:?}",
                        r.kind, r.root_slot, r.register, r.words, p.binding
                    )));
                }
            };
            Self::phoenix_v44_push_binding(
                layout,
                &mut abi,
                bindings,
                next,
                visibility,
                bytes,
                r.user_data,
                r.words,
                source,
            )?;
        }
        // Pass 2: descriptor-table CBVs. Each used CBV names a table register;
        // the numeric `table_offset_dwords` and the root-signature range must
        // agree on the same descriptor slot.
        for (ui, u) in record.used.iter().enumerate() {
            match (u.root_kind, u.kind) {
                (1, 0 | 2) => {
                    phoenix_v46_matching_root(record, u)?;
                    if u.descriptor_words!=4 || !bindings.iter().any(|b|b.visibility==visibility&&matches!(b.source,PhoenixV44Source::Direct{parameter,register,..} if parameter==usize::from(u.root_slot)&&register==u.register)){return Err(GraphicsError::InvalidDescriptor);}
                    continue;
                }
                (0, 2) => {
                    // PHOENIX_V51_MASK_RESOURCE: root kind 0 is accepted only
                    // when the exact public declaration is literal constants.
                    // No descriptor loads or raw pointers may alias this span.
                    let r = phoenix_v46_matching_root(record, u)?;
                    let p = layout
                        .model
                        .parameters
                        .get(usize::from(r.root_slot))
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Constants {
                        register,
                        space: _,
                        count,
                    } = &p.binding
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if *register != r.register
                        || r.words == 0
                        || r.words > 32
                        || r.table_offset_dwords
                            .checked_add(r.words)
                            .is_none_or(|e| e > *count)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let start = u16::from(r.user_data);
                    let end = start + r.words as u16;
                    let aliases = |base: u8, width: u16| {
                        u16::from(base) < end && start < u16::from(base) + width
                    };
                    if end > 106
                        || extents.keys().any(|&base| aliases(base, 2))
                        || descriptor_loads.keys().any(|&base| aliases(base, 4))
                    {
                        return Err(phoenix_v44_unsupported(
                            "V51 literal root used as pointer or descriptor",
                        ));
                    }
                    if !(start..end).all(|reg| {
                        abi.scalar_constants
                            .iter()
                            .any(|c| u16::from(c.sgpr) == reg)
                    }) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    // Actual register reads are verified by the graphics SSA
                    // lifter, and live root dwords by phoenix_v44_constants.
                    continue;
                }
                (3 | 5, 2) => {
                    let parameter = usize::from(u.root_slot);
                    let p = layout
                        .model
                        .parameters
                        .get(parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Table(ranges) = &p.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    // The used record must name exactly one matching table root.
                    let r = phoenix_v46_matching_root(record, u)?;
                    if !matches!(r.words, 1 | 2) || u.descriptor_words != 4 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    // PHOENIX_V66: a CBV the shader selects dynamically from
                    // this table is bound below by its dynamic transfer.
                    if u.user_data == r.user_data
                        && dynamic
                            .iter()
                            .any(|t| t.root == r.user_data && t.dwords == 4)
                    {
                        continue;
                    }
                    let native = phoenix_v64_enabled();
                    let offset = if native {
                        phoenix_v64_native_slot(
                            layout,
                            parameter,
                            u.table_offset_dwords,
                            visibility,
                            false,
                        )?
                    } else {
                        phoenix_v61_table_slot(ranges, u.table_offset_dwords, u.register, 2)?
                    };
                    if native {
                        phoenix_v64_trace(record.slot, u, offset);
                    }
                    // The shader must actually perform the scalar-buffer load
                    // that this record claims; otherwise the binding is inert.
                    let scalar_extent = descriptor_loads.remove(&u.user_data);
                    let is_indexed = indexed.remove(&u.user_data);
                    let is_dynamic = dynamic_cbvs.remove(&u.user_data);
                    if is_indexed || is_dynamic {
                        // A nonzero native stride is direct evidence. Zero is
                        // unspecified; the canonical float4 CBV layout is a
                        // deliberately opt-in experiment, never a silent guess.
                        if is_indexed
                            && u.stride != 16
                            && !(u.stride == 0
                                && std::env::var_os("XENORA_PHOENIX_V60_CBV_STRIDE16")
                                    .is_some_and(|v| v == "1"))
                        {
                            return Err(phoenix_v44_unsupported(&format!(
                                "V60 indexed CBV stride={} sgpr={} register={}",
                                u.stride, u.user_data, u.register
                            )));
                        }
                        let required_bytes = scalar_extent.unwrap_or(0);
                        let source = if native {
                            PhoenixV44Source::NativeTableCbvIndexed {
                                parameter,
                                offset,
                                required_bytes,
                            }
                        } else {
                            let space = phoenix_v44_cbv_slot(ranges, offset, u.register)?;
                            PhoenixV44Source::TableCbvIndexed {
                                parameter,
                                register: u.register,
                                space,
                                offset,
                                required_bytes,
                            }
                        };
                        Self::phoenix_v44_push_binding(
                            layout,
                            &mut abi,
                            bindings,
                            next,
                            visibility,
                            65536,
                            u.user_data,
                            4,
                            source,
                        )?;
                        if let Some(Some(oi)) = origin_of_used.get(ui) {
                            if let Some(b) = bindings.last() {
                                abi.descriptor_origin_slots
                                    .push((u.user_data, *oi, b.metal));
                            }
                        }
                        if is_indexed {
                            abi.indexed_cbvs.push(u.user_data);
                        }
                        if is_dynamic && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            static COUNT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                                eprintln!(
                                    "[PHOENIX-V65-DYNAMIC-CBV] stage={} sgpr={} table_dw={}",
                                    record.slot, u.user_data, u.table_offset_dwords
                                );
                            }
                        }
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            static COUNT: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                                eprintln!(
                                    "[PHOENIX-V60-INDEXED-CBV] stage={} sgpr={} table_dw={} stride_meta={} stride=16",
                                    record.slot, u.user_data, u.table_offset_dwords, u.stride
                                );
                            }
                        }
                        continue;
                    }
                    let Some(bytes) = scalar_extent else {
                        return Err(phoenix_v44_unsupported(&format!(
                            "table CBV used without unique s_buffer_load sgpr={} register={}",
                            u.user_data, u.register
                        )));
                    };
                    // Four descriptor dwords encode a view, not its byte extent.
                    let source = if native {
                        PhoenixV44Source::NativeTableCbv { parameter, offset }
                    } else {
                        let space = phoenix_v44_cbv_slot(ranges, offset, u.register)?;
                        PhoenixV44Source::TableCbv {
                            parameter,
                            register: u.register,
                            space,
                            offset,
                        }
                    };
                    Self::phoenix_v44_push_binding(
                        layout,
                        &mut abi,
                        bindings,
                        next,
                        visibility,
                        bytes,
                        u.user_data,
                        4,
                        source,
                    )?;
                    if let Some(Some(oi)) = origin_of_used.get(ui) {
                        if let Some(b) = bindings.last() {
                            abi.descriptor_origin_slots
                                .push((u.user_data, *oi, b.metal));
                        }
                    }
                }
                // PHOENIX_V63_ROOT_LIFETIME: administrative used record for
                // an explicitly bound literal root; preserve its actual extent.
                (0, 2) => {
                    let r = phoenix_v46_matching_root(record, u)?;
                    let parameter = usize::from(u.root_slot);
                    let p = layout
                        .model
                        .parameters
                        .get(parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Constants {
                        register, count, ..
                    } = &p.binding
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    if *register!=u.register||r.words==0||r.table_offset_dwords.checked_add(r.words).is_none_or(|n|n>*count)||u.descriptor_words!=4||
                        !bindings.iter().any(|b|b.visibility==visibility&&matches!(b.source,PhoenixV44Source::Constants{parameter:p,register,first,..} if p==parameter&&register==u.register&&first==r.table_offset_dwords)&&b.bytes==r.words*4){
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    continue;
                }
                (3, 0) if u.descriptor_words == 8 => continue,
                (3, 0) if u.descriptor_words == 4 => {
                    // Buffer (structured/raw) SRV read by s_buffer_load: the
                    // used record's 4 descriptor dwords distinguish it from
                    // the 8-dword sampled-texture SRVs the texture plan
                    // consumes. Provenance is the matching table root plus
                    // a kind-0 range in the bound root signature declaring
                    // this register; the quad is bound as a scalar-buffer
                    // snapshot like a table CBV, and draw-time resolution
                    // checks the actual heap descriptor kind at this slot
                    // (a texture SRV there rejects).
                    if indexed.contains(&u.user_data) {
                        return Err(phoenix_v44_unsupported(&format!(
                            "V46 indexed buffer SRV load is unproven sgpr={} register={} stride={}",
                            u.user_data, u.register, u.stride
                        )));
                    }
                    let scalar_extent = descriptor_loads.remove(&u.user_data);
                    let is_dynamic_scalar = dynamic_cbvs.remove(&u.user_data);
                    if scalar_extent.is_none() && !is_dynamic_scalar {
                        return Err(phoenix_v44_unsupported(&format!(
                            "V46 buffer SRV used without s_buffer_load sgpr={} register={} stride={}",
                            u.user_data, u.register, u.stride
                        )));
                    }
                    if !phoenix_v64_enabled() {
                        return Err(phoenix_v44_unsupported(&format!(
                            "V46 buffer SRV scalar load requires native table path sgpr={} register={}",
                            u.user_data, u.register
                        )));
                    }
                    let parameter = usize::from(u.root_slot);
                    let p = layout
                        .model
                        .parameters
                        .get(parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Table(ranges) = &p.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    let r = phoenix_v46_matching_root(record, u)?;
                    if !matches!(r.words, 1 | 2) {
                        return Err(phoenix_v61_invalid());
                    }
                    if !ranges.iter().any(|range| {
                        range.kind == 0
                            && matches!(range.flags, 0 | 1)
                            && u.register >= range.register
                            && u.register - range.register < range.count
                    }) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let offset = phoenix_v64_native_slot(
                        layout,
                        parameter,
                        u.table_offset_dwords,
                        visibility,
                        false,
                    )?;
                    phoenix_v64_trace(record.slot, u, offset);
                    if is_dynamic_scalar {
                        Self::phoenix_v44_push_binding(
                            layout,
                            &mut abi,
                            bindings,
                            next,
                            visibility,
                            65536,
                            u.user_data,
                            4,
                            PhoenixV44Source::NativeTableCbvIndexed {
                                parameter,
                                offset,
                                required_bytes: scalar_extent.unwrap_or(0),
                            },
                        )?;
                    } else {
                        Self::phoenix_v44_push_binding(
                            layout,
                            &mut abi,
                            bindings,
                            next,
                            visibility,
                            scalar_extent.unwrap(),
                            u.user_data,
                            4,
                            PhoenixV44Source::NativeTableCbv { parameter, offset },
                        )?;
                    }
                    if let Some(Some(oi)) = origin_of_used.get(ui) {
                        if let Some(b) = bindings.last() {
                            abi.descriptor_origin_slots
                                .push((u.user_data, *oi, b.metal));
                        }
                    }
                    continue;
                }
                (3, 0) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V46 SRV descriptor_words={} sgpr={} register={}",
                        u.descriptor_words, u.user_data, u.register
                    )));
                }
                (3 | 5, 0 | 1) | (4, 1) => continue, // separately resolved by V46 sample plan
                (3, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "descriptor-table used kind={k} (Srv/Sampler/Uav) root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
                (6, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "sampler-heap used kind={k} root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
                (rk, k) => {
                    return Err(phoenix_v44_unsupported(&format!(
                        "used kind={k} root_kind={rk} root_slot={} register={}",
                        u.root_slot, u.register
                    )));
                }
            }
        }
        // PHOENIX_V70_DESC_LIFETIME: per-destination sequence over the full
        // transfer list (matching the tag encoding in relocation); kind-6
        // sampler transfers are skipped here and planned by the texture plan.
        let mut dyn_seq: std::collections::BTreeMap<u8, u8> = std::collections::BTreeMap::new();
        for t in dynamic {
            let seq = {
                let e = dyn_seq.entry(t.dst).or_insert(0);
                let v = *e;
                *e += 1;
                v
            };
            if record
                .roots
                .iter()
                .any(|r| r.kind == 6 && r.user_data == t.root)
            {
                continue;
            }
            if !phoenix_v64_enabled() {
                return Err(phoenix_v44_unsupported(
                    "V66 dynamic descriptor requires the V64 native table path",
                ));
            }
            let mut roots = record
                .roots
                .iter()
                .filter(|r| matches!(r.kind, 3 | 5) && r.user_data == t.root);
            let r = roots.next().ok_or(GraphicsError::InvalidDescriptor)?;
            if roots.next().is_some() || !matches!(r.words, 1 | 2) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let parameter = usize::from(r.root_slot);
            if !matches!(
                layout.model.parameters.get(parameter).map(|p| &p.binding),
                Some(Binding::Table(_))
            ) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if !matches!(t.dwords, 4 | 8) {
                return Err(GraphicsError::InvalidDescriptor);
            }
            if t.dwords == 8 {
                // An 8-dword transfer is a dynamically selected SRV descriptor,
                // not a CBV: it binds through the texture plan/sampled path,
                // never as a constant-buffer binding here. Root identity and
                // width were validated above; a root outside the admitted
                // table kinds (3|5, filtered above) or an unaligned
                // destination remains a hard reject.
                if !matches!(r.kind, 3 | 5) || t.dst % 4 != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                if indexed.contains(&t.dst) {
                    return Err(phoenix_v44_unsupported(&format!(
                        "V66 dynamic SRV descriptor s{} is read by buffer_load, not image_sample",
                        t.dst
                    )));
                }
                continue;
            }
            if indexed.contains(&t.dst) {
                return Err(phoenix_v44_unsupported(&format!(
                    "V66 dynamic descriptor s{} is read by buffer_load, not s_buffer_load",
                    t.dst
                )));
            }
            let index = t
                .index
                .bind_entries_loaded(
                    |sgpr| {
                        abi.scalar_constants
                            .iter()
                            .find(|c| c.sgpr == sgpr)
                            .map(|c| (c.slot, c.word))
                    },
                    |sgpr, _| {
                        abi.scalar_buffers
                            .iter()
                            .find(|b| b.sgpr == sgpr)
                            .map(|b| b.slot)
                    },
                )
                .map_err(|sgpr| {
                    phoenix_v44_unsupported(&format!(
                        "V66 descriptor index reads s{sgpr}, which is not a bound root constant"
                    ))
                })?;
            let required_bytes = descriptor_loads.remove(&t.dst).unwrap_or(0);
            dynamic_cbvs.remove(&t.dst);
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V66-DYNAMIC-DESCRIPTOR] stage={} root=s{} parameter={parameter} dst=s{} offset={:#x} index={:?}",
                    record.slot,
                    t.root,
                    t.dst,
                    t.offset,
                    index.steps()
                );
            }
            Self::phoenix_v44_push_binding(
                layout,
                &mut abi,
                bindings,
                next,
                visibility,
                65536,
                t.dst,
                4,
                PhoenixV44Source::NativeTableCbvDynamic {
                    parameter,
                    offset: t.offset,
                    index,
                    required_bytes,
                },
            )?;
            if let Some(b) = bindings.last() {
                abi.descriptor_origin_slots.push((t.dst, 8 + seq, b.metal));
            }
        }
        if !dynamic_roots.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V66 dynamic SMEM root is not a direct CBV/SRV: {dynamic_roots:?}"
            )));
        }
        if !extents.is_empty() {
            return Err(GraphicsError::Unsupported("V44 unbound scalar pointer"));
        }
        if !descriptor_loads.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V46 unbound scalar descriptor load stage={} sgprs={descriptor_loads:?}",
                record.slot
            )));
        }
        if !indexed.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V60 indexed buffer lacks typed CBV: {indexed:?}"
            )));
        }
        if !dynamic_cbvs.is_empty() {
            return Err(phoenix_v44_unsupported(&format!(
                "V65 dynamic scalar load lacks typed CBV: {dynamic_cbvs:?}"
            )));
        }
        xenora_shader::validate_graphics_abi(&abi)
            .map_err(|e| GraphicsError::BackendError(format!("V44 stage ABI: {e}")))?;
        Ok(abi)
    }

    fn phoenix_v44_push_binding(
        layout: &RootSignature,
        abi: &mut GraphicsAbi,
        bindings: &mut Vec<PhoenixV44Binding>,
        next: &mut u8,
        visibility: u32,
        bytes: u32,
        user_data: u8,
        words: u32,
        source: PhoenixV44Source,
    ) -> Result<(), GraphicsError> {
        if *next >= 30 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let metal = *next;
        *next += 1;
        let b = PhoenixV44Binding {
            metal,
            bytes,
            visibility,
            source,
        };
        phoenix_v44_check_binding(layout, &b)?;
        if abi.constant_buffers.iter().any(|c| c.slot == metal) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        abi.constant_buffers.push(xenora_shader::ConstantBuffer {
            slot: metal,
            size: bytes,
        });
        if matches!(source, PhoenixV44Source::Constants { .. }) {
            if bytes / 4 != words
                || u32::from(user_data)
                    .checked_add(words)
                    .is_none_or(|end| end > 106)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            for word in 0..words {
                abi.scalar_constants.push(xenora_shader::ScalarConstant {
                    sgpr: user_data + word as u8,
                    slot: metal,
                    word,
                });
            }
        } else {
            abi.scalar_buffers.push(xenora_shader::ScalarBuffer {
                sgpr: user_data,
                slot: metal,
            });
        }
        bindings.push(b);
        Ok(())
    }

    fn phoenix_v44_create_numeric(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        vs: &crate::cci::NativeRecordCensus,
        ps: &crate::cci::NativeRecordCensus,
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        if vs.slot != "VS"
            || ps.slot != "PS"
            || !spec.abi.scalar_constants.is_empty()
            || !spec.abi.scalar_buffers.is_empty()
            || !spec.abi.constant_buffers.is_empty()
            || !spec.abi.texture_bindings.is_empty()
        {
            return Err(phoenix_v61_invalid());
        }
        let layout = self
            .root_signatures
            .get(&root)
            .ok_or_else(|| phoenix_v61_invalid())?;
        // Exact-key hit: skip extent/relocate/stage/sample/texture planning
        // and go straight to the explicit create below, which still applies
        // the device and render-target gates to this attempt's own state.
        let plan_cache_key = phoenix_v44_plan_cache_key(vertex, pixel, vs, ps, layout, &spec.abi);
        if let Some(cached) = phoenix_v44_plan_cache_get(&plan_cache_key) {
            return self.phoenix_v46_create_explicit(
                device,
                &cached.vertex,
                &cached.pixel,
                root,
                spec,
                &cached.vertex_abi,
                &cached.pixel_abi,
                cached.bindings,
                cached.textures,
                depth_state,
                stencil,
            );
        }
        // PHOENIX_V47_SHADER_EXECUTION: both stages use one executable extent.
        // PHOENIX_V70_DIAGNOSTICS: per-category totals with (identity,
        // reason) deduplication, alongside the existing V46/V37.1 lines.
        let v70_id = phoenix_v70_identity(vertex, pixel);
        let vertex = xenora_shader::phoenix_v47_graphics_extent(vertex).map_err(|e| {
            phoenix_v70_diag(0, v70_id, &format!("stage=VS {e}"));
            GraphicsError::BackendError(format!("V47 VS decode: {e}"))
        })?;
        let pixel = xenora_shader::phoenix_v47_graphics_extent(pixel).map_err(|e| {
            phoenix_v70_diag(0, v70_id, &format!("stage=PS {e}"));
            GraphicsError::BackendError(format!("V47 PS decode: {e}"))
        })?;
        let (vcode, vrecord, vdynamic, vorigins) =
            phoenix_v50_relocate_stage(vertex, vs).map_err(|e| {
                phoenix_v70_diag(1, v70_id, &format!("stage=VS {e:?}"));
                e
            })?;
        let (pcode, precord, pdynamic, porigins) =
            phoenix_v50_relocate_stage(pixel, ps).map_err(|e| {
                phoenix_v70_diag(1, v70_id, &format!("stage=PS {e:?}"));
                e
            })?;
        // PHOENIX_V70_DYNAMIC_SAMPLER: split proven dynamic transfers by
        // entry-root kind before the records are shadowed by relocated ones.
        let (_vdynamic_cbv, vdynamic_samplers, vdynamic_srvs) =
            phoenix_v70_partition_dynamic(vs, &vdynamic)?;
        let (_pdynamic_cbv, pdynamic_samplers, pdynamic_srvs) =
            phoenix_v70_partition_dynamic(ps, &pdynamic)?;
        let (vertex, pixel, vs, ps) = (vcode.as_slice(), pcode.as_slice(), &vrecord, &precord);
        let mut next = 1;
        let mut bindings = Vec::new();
        phoenix_v62_root_contract(root, vs, layout);
        phoenix_v62_root_contract(root, ps, layout);
        let v = Self::phoenix_v66_stage(
            vertex,
            vs,
            layout,
            &spec.abi,
            &mut next,
            &mut bindings,
            &vdynamic,
            &vorigins,
        )
        .map_err(|e| {
            let m = if format!("{e:?}").contains("SMEM") || format!("{e:?}").contains("pointer") {
                2
            } else {
                3
            };
            phoenix_v70_diag(m, v70_id, &format!("stage=VS {e:?}"));
            phoenix_v63_stage_error("VS", vs, e)
        })?;
        let mut p = Self::phoenix_v66_stage(
            pixel,
            ps,
            layout,
            &spec.abi,
            &mut next,
            &mut bindings,
            &pdynamic,
            &porigins,
        )
        .map_err(|e| {
            let m = if format!("{e:?}").contains("SMEM") || format!("{e:?}").contains("pointer") {
                2
            } else {
                3
            };
            phoenix_v70_diag(m, v70_id, &format!("stage=PS {e:?}"));
            phoenix_v63_stage_error("PS", ps, e)
        })?;
        let pairs =
            xenora_shader::phoenix_v46_sample_pairs(pixel).map_err(GraphicsError::Unsupported)?;
        let vpairs =
            xenora_shader::phoenix_v46_sample_pairs(vertex).map_err(GraphicsError::Unsupported)?;
        // Bind dynamic sampler indices against each stage's own scalar
        // constants: the index program reads that stage's entry user data,
        // so a vertex-stage index must never resolve through pixel bindings.
        let bind_dynamic_samplers =
            |list: &[PhoenixV70DynamicSampler],
             abi: &xenora_shader::GraphicsAbi,
             stage: &str|
             -> Result<Vec<PhoenixV70DynamicSampler>, GraphicsError> {
                let mut out = Vec::with_capacity(list.len());
                for d in list {
                    let index=d.index.bind_entries_loaded(|sgpr|abi.scalar_constants.iter().find(|c|c.sgpr==sgpr).map(|c|(c.slot,c.word)),|sgpr,_|abi.scalar_buffers.iter().find(|b|b.sgpr==sgpr).map(|b|b.slot))
                    .map_err(|sgpr|phoenix_v44_unsupported(&format!("V70 dynamic sampler index ({stage}) reads s{sgpr}, which is not a bound root constant")))?;
                    out.push(PhoenixV70DynamicSampler { index, ..*d });
                }
                Ok(out)
            };
        let vdynamic_samplers = bind_dynamic_samplers(&vdynamic_samplers, &v, "VS")?;
        let pdynamic_samplers = bind_dynamic_samplers(&pdynamic_samplers, &p, "PS")?;
        // Same per-stage binding for dynamic SRV indices (see above).
        let bind_dynamic_srvs = |list: &[PhoenixV70DynamicSrv],
                                 abi: &xenora_shader::GraphicsAbi,
                                 stage: &str|
         -> Result<Vec<PhoenixV70DynamicSrv>, GraphicsError> {
            let mut out = Vec::with_capacity(list.len());
            for d in list {
                let index=d.index.bind_entries_loaded(|sgpr|abi.scalar_constants.iter().find(|c|c.sgpr==sgpr).map(|c|(c.slot,c.word)),|sgpr,_|abi.scalar_buffers.iter().find(|b|b.sgpr==sgpr).map(|b|b.slot))
                    .map_err(|sgpr|phoenix_v44_unsupported(&format!("V70 dynamic SRV index ({stage}) reads s{sgpr}, which is not a bound root constant")))?;
                out.push(PhoenixV70DynamicSrv { index, ..*d });
            }
            Ok(out)
        };
        let vdynamic_srvs = bind_dynamic_srvs(&vdynamic_srvs, &v, "VS")?;
        let pdynamic_srvs = bind_dynamic_srvs(&pdynamic_srvs, &p, "PS")?;
        let vloads = xenora_shader::phoenix_v70_load_resources(vertex)
            .map_err(GraphicsError::Unsupported)?;
        let ploads =
            xenora_shader::phoenix_v70_load_resources(pixel).map_err(GraphicsError::Unsupported)?;
        // 4-dword buffer SRVs bound by the stage as scalar buffers are not
        // sampled resources: remove exactly those used entries (with their
        // origin indices remapped) from the record handed to the texture
        // plan, whose sampled-SRV consumption check covers 8-dword SRVs.
        let without_bound_buffer_srvs =
            |record: &crate::cci::NativeRecordCensus,
             abi: &GraphicsAbi,
             origins: &[Option<u8>]|
             -> (crate::cci::NativeRecordCensus, Vec<Option<u8>>) {
                let mut used = Vec::with_capacity(record.used.len());
                let mut filtered_origins = Vec::with_capacity(record.used.len());
                for (index, entry) in record.used.iter().enumerate() {
                    let bound_buffer_srv = entry.kind == 0
                        && entry.root_kind == 3
                        && entry.descriptor_words == 4
                        && abi.scalar_buffers.iter().any(|b| b.sgpr == entry.user_data);
                    if !bound_buffer_srv {
                        used.push(entry.clone());
                        filtered_origins.push(origins.get(index).copied().flatten());
                    }
                }
                let mut filtered = record.clone();
                filtered.used = used;
                (filtered, filtered_origins)
            };
        let (vs_texture_record, vs_texture_origins) = without_bound_buffer_srvs(vs, &v, &vorigins);
        phoenix_v46_texture_plan(
            &vs_texture_record,
            layout,
            &vpairs,
            &vdynamic_samplers,
            &vdynamic_srvs,
            &vloads,
            &vs_texture_origins,
        )
        .map_err(|e| phoenix_v61_context("VS texture plan", vs, layout, e))?;
        let (ps_texture_record, ps_texture_origins) = without_bound_buffer_srvs(ps, &p, &porigins);
        let (texture_abi, textures, texture_origin_slots) = phoenix_v46_texture_plan(
            &ps_texture_record,
            layout,
            &pairs,
            &pdynamic_samplers,
            &pdynamic_srvs,
            &ploads,
            &ps_texture_origins,
        )
        .map_err(|e| phoenix_v61_context("PS texture plan", ps, layout, e))?;
        p.descriptor_origin_slots.extend(texture_origin_slots);
        for &(r, s) in &pairs {
            for (base, len) in [(u16::from(r), 8u16), (u16::from(s), 4u16)] {
                let constants_overlap = p
                    .scalar_constants
                    .iter()
                    .any(|c| (base..base + len).contains(&u16::from(c.sgpr)));
                let buffers_overlap = p
                    .scalar_buffers
                    .iter()
                    .any(|b| u16::from(b.sgpr) < base + len && base < u16::from(b.sgpr) + 4);
                // PHOENIX_V70_DESC_LIFETIME: a CBV quad overlapping the sample
                // span is sequential reuse when the timed tag proves the
                // sample span materialized before this sample (the V63
                // timed-texture contract), same as the constants case.
                if (buffers_overlap || constants_overlap)
                    && !xenora_shader::phoenix_v63_timed_sample_span(pixel, base as u8, len as u8)
                        .map_err(GraphicsError::Unsupported)?
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                if constants_overlap {
                    eprintln!("[PHOENIX-V63-TIMED-TEXTURE] base={base} words={len}");
                }
            }
        }
        p.texture_bindings = texture_abi;
        xenora_shader::validate_graphics_abi(&p)
            .map_err(|e| GraphicsError::BackendError(format!("V46 sample ABI: {e}")))?;
        let vertex = xenora_shader::phoenix_v33b_graphics_code(vertex, vs.wave32)
            .map_err(GraphicsError::Unsupported)?;
        let pixel = xenora_shader::phoenix_v33b_graphics_code(pixel, ps.wave32)
            .map_err(GraphicsError::Unsupported)?;
        // Cache the successful plan before the explicit create: downstream
        // gate/compile rejections must not discard it, because the next
        // attempt (e.g. another render-target format) reuses this plan.
        phoenix_v44_plan_cache_put(
            plan_cache_key,
            PhoenixV44CachedPlan {
                vertex: vertex.to_vec(),
                pixel: pixel.to_vec(),
                vertex_abi: v.clone(),
                pixel_abi: p.clone(),
                bindings: bindings.clone(),
                textures: textures.clone(),
            },
        );
        self.phoenix_v46_create_explicit(
            device,
            vertex,
            pixel,
            root,
            spec,
            &v,
            &p,
            bindings,
            textures,
            depth_state,
            stencil,
        )
    }

    /// Public typed ABI for authored fixtures. Table CBVs are explicitly
    /// named here, not inferred from an opaque numeric XDAT resource record.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v44_create_explicit(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        v: &GraphicsAbi,
        p: &GraphicsAbi,
        bindings: Vec<PhoenixV44Binding>,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.phoenix_v46_create_explicit(
            device,
            vertex,
            pixel,
            root,
            spec,
            v,
            p,
            bindings,
            Vec::new(),
            depth_state,
            stencil,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v46_create_explicit(
        &mut self,
        device: GraphicsHandle,
        vertex: &[u8],
        pixel: &[u8],
        root: GraphicsHandle,
        spec: &crate::graphics_pipeline::PipelineSpec,
        v: &GraphicsAbi,
        p: &GraphicsAbi,
        bindings: Vec<PhoenixV44Binding>,
        textures: Vec<PhoenixV44Texture>,
        depth_state: [u32; 2],
        stencil: [u32; 7],
    ) -> Result<GraphicsHandle, GraphicsError> {
        let layout = self
            .root_signatures
            .get(&root)
            .ok_or_else(|| phoenix_v61_invalid())?;
        // Per-conjunct diagnostics for the explicit subset gate below:
        // same acceptance semantics and evaluation order as the former
        // single opaque rejection, with the failing conjunct named.
        if layout.device != device || !self.devices.contains_key(&device) {
            return Err(GraphicsError::Unsupported("V44 explicit device mismatch"));
        }
        let formats = spec.render_targets.active();
        if !(1..=8).contains(&formats.len()) {
            return Err(GraphicsError::Unsupported(
                "V44 explicit render target count",
            ));
        }
        if formats
            .iter()
            .any(|&fmt| !matches!(fmt, 28 | 87 | 10 | 24 | 29 | 61 | 65 | 91))
        {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                eprintln!(
                    "[PHOENIX-V44-RT-REJECT] active={:?} count={} raw={:?}",
                    spec.render_targets.active(),
                    spec.render_targets.count,
                    spec.render_targets.formats
                );
            }
            return Err(GraphicsError::Unsupported(
                "V44 explicit render target format",
            ));
        }
        if !matches!(spec.depth_format, 0 | 20) {
            return Err(GraphicsError::Unsupported("V44 explicit depth format"));
        }
        if spec.sample.count != 1 || spec.sample_mask != u32::MAX {
            return Err(GraphicsError::Unsupported("V44 explicit sample state"));
        }
        if !matches!(
            spec.topology,
            crate::pipeline_stream::PrimitiveTopology::Triangle
                | crate::pipeline_stream::PrimitiveTopology::RectList
        ) {
            return Err(GraphicsError::Unsupported("V44 explicit topology"));
        }
        if spec.rasterizer.fill_mode != 3
            || !matches!(spec.rasterizer.cull_mode, 1 | 3)
            || spec.rasterizer.depth_bias != 0
            || spec.rasterizer.depth_bias_clamp != 0.0
            || spec.rasterizer.slope_scaled_depth_bias != 0.0
            || spec.rasterizer.forced_sample_count != 0
            || spec.rasterizer.conservative_raster != 0
            || !spec.rasterizer.depth_clip_enable
            || spec.rasterizer.multisample_enable
            || spec.rasterizer.antialiased_line_enable
        {
            return Err(GraphicsError::Unsupported("V44 explicit rasterizer state"));
        }
        if !matches!(depth_state[0], 1..=8)
            || depth_state[1] > 1
            || stencil[0] > 1
            || (spec.depth_format == 0 && (depth_state != [8, 0] || stencil[0] != 0))
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit depth/stencil state",
            ));
        }
        if v.vertex_buffers.len() != 1
            || v.vertex_buffers[0].slot != 0
            || v.vertex_buffers[0].step_rate != xenora_shader::InputRate::PerVertex
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit vertex buffer layout",
            ));
        }
        if v.vertex_attributes.is_empty() {
            return Err(GraphicsError::Unsupported("V44 explicit vertex attributes"));
        }
        if v.vertex_buffers != spec.abi.vertex_buffers
            || v.vertex_attributes != spec.abi.vertex_attributes
            || !p.vertex_buffers.is_empty()
            || !p.vertex_attributes.is_empty()
        {
            return Err(GraphicsError::Unsupported(
                "V44 explicit stage ABI mismatch",
            ));
        }
        if !v.texture_bindings.is_empty() || p.texture_bindings.len() != textures.len() {
            return Err(GraphicsError::Unsupported("V44 explicit texture bindings"));
        }
        for abi in [v, p] {
            xenora_shader::validate_graphics_abi(abi)
                .map_err(|e| GraphicsError::BackendError(format!("V44 graphics ABI: {e}")))?;
        }
        let mut draw = GraphicsAbi {
            indexed_cbvs: Vec::new(),
            vertex_buffers: v.vertex_buffers.clone(),
            vertex_attributes: v.vertex_attributes.clone(),
            ..GraphicsAbi::default()
        };
        for (abi, vis) in [(v, 1u32), (p, 5u32)] {
            for cb in &abi.constant_buffers {
                if bindings
                    .iter()
                    .filter(|b| b.metal == cb.slot && b.bytes == cb.size && b.visibility == vis)
                    .count()
                    != 1
                    || draw.constant_buffers.iter().any(|b| b.slot == cb.slot)
                {
                    return Err(phoenix_v61_invalid());
                }
                draw.constant_buffers.push(*cb);
            }
        }
        if draw.constant_buffers.len() != bindings.len() {
            return Err(phoenix_v61_invalid());
        }
        for b in &bindings {
            phoenix_v44_check_binding(layout, b)?;
        }
        let attachments = formats
            .iter()
            .enumerate()
            .map(|(i, &format)| {
                crate::graphics_pipeline::attachment_blend(&spec.blend, i)
                    .map(|blend| (format, blend))
                    .ok_or_else(phoenix_v61_invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let color = spec.render_targets.active()[0];
        let compiler = self
            .phoenix_v44_compiler
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        if self.phoenix_v44_renderer.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let compiled =
            compiler(vertex, pixel, v, p, &attachments, spec.depth_format).map_err(|e| {
                phoenix_v70_diag(
                    4,
                    phoenix_v70_identity(vertex, pixel),
                    &format!("native compile {e:?}"),
                );
                e
            })?;
        let deferred = compiled.prepared_desc.as_ref().is_some_and(|desc| {
            desc.msl == compiled.msl && desc.expected_fragment_slots.is_some()
        });
        if (compiled.prepared.is_none() && !deferred) || compiled.uses_textures == textures.is_empty() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let plan = PhoenixV44Plan {
            topology: spec.topology,
            root,
            bindings,
            textures,
            color,
            additional_formats: formats[1..].to_vec(),
            depth: spec.depth_format,
            depth_state,
            stencil,
        };
        let handle = self.allocate_handle();
        self.rdna2_pipelines.insert(
            handle,
            Rdna2PipelineEntry {
                device,
                compiled: Some(compiled),
                abi: Some(draw),
                phoenix_v27_roots: None,
                phoenix_v36_graphics: None,
                phoenix_v44: Some(plan),
            },
        );
        self.bump_rdna2_pipelines_version();
        self.milestone_pipelines_created = self.milestone_pipelines_created.saturating_add(1);
        eprintln!(
            "[PHOENIX-V44-PSO] registered explicit pipeline handle={} color={color}",
            handle.to_u64()
        );
        Ok(handle)
    }

    fn phoenix_v44_buffer(
        &self,
        memory: &GuestMemory,
        device: GraphicsHandle,
        handle: GraphicsHandle,
        offset: usize,
        bytes: u32,
        required: u32,
    ) -> Result<Vec<u8>, GraphicsError> {
        self.phoenix_v44_buffer_window(
            memory,
            device,
            handle,
            offset,
            bytes,
            required,
            bytes as usize,
        )
    }

    /// Like [`Self::phoenix_v44_buffer`] but the result is zero-padded to
    /// `window` bytes in its single allocation (the copied bytes occupy
    /// the prefix), instead of allocating `bytes` and then reallocating
    /// and copying again via `resize(window, 0)`.
    fn phoenix_v44_buffer_window(
        &self,
        memory: &GuestMemory,
        device: GraphicsHandle,
        handle: GraphicsHandle,
        offset: usize,
        bytes: u32,
        required: u32,
        window: usize,
    ) -> Result<Vec<u8>, GraphicsError> {
        let r = self
            .resources
            .get(&handle)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if r.device != device
            || r.desc.dimension != ResourceDimension::Buffer
            || (r.state.0 != 0 && (r.state.0 & !READ_STATES != 0 || r.state.0 & required == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if bytes as usize > window {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut out = vec![0; window];
        Self::read_resource(r, memory, offset, &mut out[..bytes as usize])?;
        Ok(out)
    }
    fn phoenix_v44_constants(
        &self,
        st: &PhoenixV36ExecState,
        plan: &PhoenixV44Plan,
        device: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        let (root, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if *root != plan.root || layout.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Resource-backed buffer-SRV heap descriptors a scalar-load snapshot
        // may read through: (resource, byte offset in it, view bytes).
        // Texture SRVs and every other descriptor kind return None.
        let srv_buffer_view = |d: &Descriptor| -> Option<(GraphicsHandle, u64, u64)> {
            let (resource, offset, bytes) = match d {
                Descriptor::StructuredBufferSrv {
                    resource,
                    first,
                    count,
                    stride,
                } => (
                    *resource,
                    first.checked_mul(u64::from(*stride))?,
                    u64::from(*count).checked_mul(u64::from(*stride))?,
                ),
                Descriptor::RawBufferSrv {
                    resource,
                    _offset,
                    _element_count,
                }
                | Descriptor::R32UintBufferSrv {
                    resource,
                    _offset,
                    _element_count,
                } => (
                    *resource,
                    *_offset,
                    u64::from(*_element_count).checked_mul(4)?,
                ),
                Descriptor::R16UintBufferSrv {
                    resource,
                    _offset,
                    _element_count,
                } => (
                    *resource,
                    *_offset,
                    u64::from(*_element_count).checked_mul(2)?,
                ),
                Descriptor::R8UintBufferSrv {
                    resource,
                    _offset,
                    _element_count,
                } => (*resource, *_offset, u64::from(*_element_count)),
                _ => return None,
            };
            Some((resource, offset, bytes))
        };
        let mut streams = Vec::with_capacity(plan.bindings.len());
        let mut deferred = Vec::with_capacity(plan.bindings.len());
        for b in &plan.bindings {
            let table_offset = phoenix_v44_check_binding(layout, b)?;
            let bytes = match b.source {
                // Resolved below, once every root-constant stream exists.
                PhoenixV44Source::NativeTableCbvDynamic { .. } => {
                    deferred.push(streams.len());
                    Vec::new()
                }
                PhoenixV44Source::Constants {
                    parameter, first, ..
                } => {
                    let words = st
                        .bindings
                        .root_constants
                        .get(&parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let written = st
                        .bindings
                        .phoenix_v44_written
                        .get(&parameter)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let end = first
                        .checked_add(b.bytes / 4)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if !(first..end).all(|i| written.contains(&i)) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slice = words
                        .get(first as usize..end as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let mut bytes = Vec::with_capacity(slice.len() * 4);
                    for w in slice {
                        bytes.extend_from_slice(&w.to_le_bytes());
                    }
                    bytes
                }
                PhoenixV44Source::Direct {
                    parameter,
                    kind,
                    dynamic,
                    ..
                } => {
                    let (addr, align, required) = if kind == 2 {
                        (
                            st.bindings.root_cbvs.get(&parameter),
                            256,
                            ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                        )
                    } else {
                        (
                            st.bindings.root_srvs.get(&parameter),
                            4,
                            if b.visibility == 1 {
                                ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                            } else {
                                ResourceStates::PIXEL_SHADER_RESOURCE.0
                            },
                        )
                    };
                    let addr = *addr.ok_or(GraphicsError::InvalidDescriptor)?;
                    if addr == 0 || addr % align != 0 {
                        return Err(GraphicsError::InvalidGpuAddress);
                    }
                    if dynamic {
                        // The offset is only known on the GPU. Copy the root's
                        // real bytes (at most 64 KiB) and never read neighbouring
                        // guest memory; the shader bounds-checks the window.
                        let (handle, off) = self.translate_gpu_address(device, addr, 4)?;
                        let len = self
                            .resources
                            .get(&handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?
                            .data
                            .len();
                        let available = u32::try_from(len.saturating_sub(off).min(65536))
                            .map_err(|_| GraphicsError::InvalidDescriptor)?
                            & !3;
                        if available == 0 || b.bytes != 65536 {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                        self.phoenix_v44_buffer_window(
                            memory, device, handle, off, available, required, 65536,
                        )?
                    } else {
                        let (handle, off) =
                            self.translate_gpu_address(device, addr, u64::from(b.bytes))?;
                        self.phoenix_v44_buffer(memory, device, handle, off, b.bytes, required)?
                    }
                }
                PhoenixV44Source::TableCbvIndexed {
                    parameter,
                    required_bytes,
                    ..
                }
                | PhoenixV44Source::NativeTableCbvIndexed {
                    parameter,
                    required_bytes,
                    ..
                } => {
                    let heap_id = st
                        .bindings
                        .srv_heap
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if self
                        .descriptor_heaps
                        .get(&heap_id)
                        .is_none_or(|h| h.device != device)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let d = self.resolve_table(
                        &st.bindings,
                        RequiredTableBinding {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        Some(heap_id),
                    )?;
                    match d {
                        Descriptor::Cbv {
                            resource,
                            offset,
                            size,
                        } => {
                            if size == 0
                                || size % 16 != 0
                                || size > 65536
                                || size < required_bytes
                                || b.bytes != 65536
                            {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                            // Snapshot only actual view bytes, never read neighboring memory.
                            self.phoenix_v44_buffer_window(
                                memory,
                                device,
                                resource,
                                usize::try_from(offset)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                                size,
                                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                                65536,
                            )?
                        }
                        srv if srv_buffer_view(&srv).is_some() => {
                            // Dynamic-offset scalar load through a buffer SRV
                            // (bound above reusing this indexed source): the
                            // same 64 KiB window snapshot as a dynamic CBV,
                            // admitted only when the whole view fits it.
                            let (resource, view_offset, view_bytes) =
                                srv_buffer_view(&srv).unwrap();
                            if view_bytes == 0
                                || view_bytes > 65536
                                || view_bytes < u64::from(required_bytes)
                                || b.bytes != 65536
                            {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                            self.phoenix_v44_buffer_window(
                                memory,
                                device,
                                resource,
                                usize::try_from(view_offset)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                                u32::try_from(view_bytes)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                                if b.visibility == 1 {
                                    ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                                } else {
                                    ResourceStates::PIXEL_SHADER_RESOURCE.0
                                },
                                65536,
                            )?
                        }
                        _ => return Err(GraphicsError::InvalidDescriptor),
                    }
                }
                PhoenixV44Source::TableCbv { parameter, .. }
                | PhoenixV44Source::NativeTableCbv { parameter, .. } => {
                    let heap_id = st
                        .bindings
                        .srv_heap
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if self
                        .descriptor_heaps
                        .get(&heap_id)
                        .is_none_or(|h| h.device != device)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let d = self.resolve_table(
                        &st.bindings,
                        RequiredTableBinding {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        Some(heap_id),
                    )?;
                    match d {
                        Descriptor::Cbv {
                            resource,
                            offset,
                            size,
                        } => {
                            if size < b.bytes {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                            self.phoenix_v44_buffer(
                                memory,
                                device,
                                resource,
                                usize::try_from(offset)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                                b.bytes,
                                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                            )?
                        }
                        srv if srv_buffer_view(&srv).is_some() => {
                            // Static scalar load through a buffer SRV bound
                            // by the stage (see the V46 buffer-SRV arm):
                            // snapshot exactly the proven load extent from
                            // the view start, in shader-resource state.
                            let (resource, view_offset, view_bytes) =
                                srv_buffer_view(&srv).unwrap();
                            if view_bytes < u64::from(b.bytes) {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                            self.phoenix_v44_buffer(
                                memory,
                                device,
                                resource,
                                usize::try_from(view_offset)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                                b.bytes,
                                if b.visibility == 1 {
                                    ResourceStates::NON_PIXEL_SHADER_RESOURCE.0
                                } else {
                                    ResourceStates::PIXEL_SHADER_RESOURCE.0
                                },
                            )?
                        }
                        _ => return Err(GraphicsError::InvalidDescriptor),
                    }
                }
                PhoenixV44Source::TableSrv { .. }
                | PhoenixV44Source::NativeTableSrv { .. }
                | PhoenixV44Source::NativeTableSrvDynamic { .. } => {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            };
            streams.push(AbiBufferStream {
                slot: b.metal,
                bytes,
            });
        }
        // PHOENIX_V66_DYNAMIC_DESCRIPTORS: evaluate the proven scalar index
        // from the live root constants, then resolve that exact descriptor
        // from the bound heap. No fallback slot is ever substituted.
        for i in deferred {
            let b = &plan.bindings[i];
            let PhoenixV44Source::NativeTableCbvDynamic {
                parameter,
                offset,
                index,
                required_bytes,
            } = b.source
            else {
                return Err(GraphicsError::InvalidDescriptor);
            };
            let value = index
                .eval(|slot, word| {
                    let stream = streams.iter().find(|s| s.slot == slot)?;
                    let at = usize::try_from(word).ok()?.checked_mul(4)?;
                    stream
                        .bytes
                        .get(at..at.checked_add(4)?)
                        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                })
                .map_err(|e| GraphicsError::BackendError(format!("V66 descriptor index: {e}")))?;
            let byte = offset
                .checked_add(value)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if byte % 4 != 0 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, b.visibility, false)?;
            let heap_id = st
                .bindings
                .srv_heap
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if self
                .descriptor_heaps
                .get(&heap_id)
                .is_none_or(|h| h.device != device)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let d = self.resolve_table(
                &st.bindings,
                RequiredTableBinding {
                    parameter,
                    descriptor_offset: slot,
                },
                Some(heap_id),
            )?;
            let Descriptor::Cbv {
                resource,
                offset: view,
                size,
            } = d
            else {
                return Err(GraphicsError::InvalidDescriptor);
            };
            if size == 0 || size > 65536 || size < required_bytes || b.bytes != 65536 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Only actual view bytes; the shader bounds-checks the window.
            let window = self.phoenix_v44_buffer_window(
                memory,
                device,
                resource,
                usize::try_from(view).map_err(|_| GraphicsError::InvalidDescriptor)?,
                size,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                65536,
            )?;
            // Cached per process (submit_sync.rs census pattern): this
            // runs per draw, and a per-draw `var_os` locks the environment.
            static SLOT86_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let slot86_trace =
                *SLOT86_TRACE.get_or_init(|| std::env::var_os("XENORA_SLOT86_TRACE").is_some());
            if slot86_trace {
                static COUNT: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!(
                        "[PHOENIX-V66-DYNAMIC-DRAW] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot} size={size}"
                    );
                }
            }
            streams[i].bytes = window;
        }
        Ok(streams)
    }

    /// Complete rectangle-list vertices to a triangle list, input space.
    ///
    /// `staged` holds `3 * rects` stride-sized vertices. Each rectangle
    /// emits `(v0, v1, v2, v0, v2, v3)` where `v3` is the corner opposite
    /// the rectangle corner vertex: the vertex sharing x with one other
    /// and y with the remaining one, detected on the first float x/y
    /// attribute when present (defaulting to v1, the corner between the
    /// other two). `v3 = p + q - corner` per attribute component; bytes no
    /// known attribute covers keep v0's value.
    fn expand_rect_vertices(
        staged: &[u8],
        stride: usize,
        attributes: &[xenora_shader::VertexAttribute],
    ) -> Option<Vec<u8>> {
        use xenora_shader::VertexFormat;
        if stride == 0 || staged.len() % (3 * stride) != 0 {
            return None;
        }
        fn v(bytes: &[u8], stride: usize, i: usize) -> &[u8] {
            &bytes[i * stride..(i + 1) * stride]
        }
        fn rd_f32(bytes: &[u8], o: usize) -> f32 {
            f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
        }
        // Attribute plan, hoisted out of the rectangle loop: the buffer-0
        // filter, the in-stride check and the format class are invariant
        // across rectangles, so resolve them once (in attribute order, so
        // overlapping attributes still overwrite in the same sequence).
        // The common few attributes live in a stack array; only a longer
        // list spills to a heap Vec, once per call rather than per rect.
        #[derive(Clone, Copy)]
        enum AttrKind {
            Float,
            Uint,
            Unorm8,
            Snorm8,
            Wrap8,
        }
        fn apply_plan(
            plan: &[(usize, usize, AttrKind)],
            p: &[u8],
            q: &[u8],
            c: &[u8],
            fourth: &mut [u8],
        ) {
            for &(at, width, kind) in plan {
                match kind {
                    AttrKind::Float => {
                        for (d, ((pb, qb), cb)) in fourth[at..at + width].chunks_exact_mut(4).zip(
                            p[at..at + width]
                                .chunks_exact(4)
                                .zip(q[at..at + width].chunks_exact(4))
                                .zip(c[at..at + width].chunks_exact(4)),
                        ) {
                            let value = f32::from_le_bytes(pb.try_into().unwrap())
                                + f32::from_le_bytes(qb.try_into().unwrap())
                                - f32::from_le_bytes(cb.try_into().unwrap());
                            d.copy_from_slice(&value.to_le_bytes());
                        }
                    }
                    AttrKind::Uint => {
                        for (d, ((pb, qb), cb)) in fourth[at..at + width].chunks_exact_mut(4).zip(
                            p[at..at + width]
                                .chunks_exact(4)
                                .zip(q[at..at + width].chunks_exact(4))
                                .zip(c[at..at + width].chunks_exact(4)),
                        ) {
                            let value = u32::from_le_bytes(pb.try_into().unwrap())
                                .wrapping_add(u32::from_le_bytes(qb.try_into().unwrap()))
                                .wrapping_sub(u32::from_le_bytes(cb.try_into().unwrap()));
                            d.copy_from_slice(&value.to_le_bytes());
                        }
                    }
                    AttrKind::Unorm8 => {
                        for (d, ((pb, qb), cb)) in fourth[at..at + 4].iter_mut().zip(
                            p[at..at + 4]
                                .iter()
                                .zip(q[at..at + 4].iter())
                                .zip(c[at..at + 4].iter()),
                        ) {
                            *d = (i32::from(*pb) + i32::from(*qb) - i32::from(*cb)).clamp(0, 255)
                                as u8;
                        }
                    }
                    AttrKind::Snorm8 => {
                        for (d, ((pb, qb), cb)) in fourth[at..at + 4].iter_mut().zip(
                            p[at..at + 4]
                                .iter()
                                .zip(q[at..at + 4].iter())
                                .zip(c[at..at + 4].iter()),
                        ) {
                            // `as i8` sign-extends exactly as the former
                            // `b >= 128 ? b - 256 : b` branch did.
                            let value = (i32::from(*pb as i8) + i32::from(*qb as i8)
                                - i32::from(*cb as i8))
                            .clamp(-128, 127);
                            *d = value as u8;
                        }
                    }
                    AttrKind::Wrap8 => {
                        for (d, ((pb, qb), cb)) in fourth[at..at + 4].iter_mut().zip(
                            p[at..at + 4]
                                .iter()
                                .zip(q[at..at + 4].iter())
                                .zip(c[at..at + 4].iter()),
                        ) {
                            *d = pb.wrapping_add(*qb).wrapping_sub(*cb);
                        }
                    }
                }
            }
        }
        // Corner detection on the first float attribute with >= 2 components.
        let position_at = attributes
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
        const STACK_PLAN: usize = 16;
        let mut stack_plan = [(0usize, 0usize, AttrKind::Wrap8); STACK_PLAN];
        let mut stack_len = 0usize;
        let mut spill_plan: Vec<(usize, usize, AttrKind)> = Vec::new();
        for attr in attributes.iter().filter(|a| a.buffer == 0) {
            let at = attr.offset as usize;
            let width = attr.format.byte_width() as usize;
            if at + width > stride {
                continue;
            }
            let kind = match attr.format {
                VertexFormat::Float32
                | VertexFormat::Float32x2
                | VertexFormat::Float32x3
                | VertexFormat::Float32x4 => AttrKind::Float,
                VertexFormat::Uint32
                | VertexFormat::Uint32x2
                | VertexFormat::Uint32x3
                | VertexFormat::Uint32x4 => AttrKind::Uint,
                VertexFormat::Unorm8x4 => AttrKind::Unorm8,
                VertexFormat::Snorm8x4 => AttrKind::Snorm8,
                VertexFormat::Uint8x4 | VertexFormat::Sint8x4 => AttrKind::Wrap8,
            };
            if stack_len < STACK_PLAN {
                stack_plan[stack_len] = (at, width, kind);
                stack_len += 1;
            } else {
                spill_plan.push((at, width, kind));
            }
        }
        let stack_plan = &stack_plan[..stack_len];
        // Corner for one rectangle. When v1 satisfies the corner predicate
        // the result is 1 either way (unique candidate -> v1; any other
        // count -> the default 1), so the usual rectangle order is decided
        // by v1's two comparisons alone and the remaining loads and checks
        // run only when v1 is not the corner. With no float x/y attribute
        // the corner is v1 by definition and no float is read at all.
        let corner_of = |bytes: &[u8]| -> usize {
            let Some(at) = position_at else { return 1 };
            let (x1, y1) = (rd_f32(bytes, stride + at), rd_f32(bytes, stride + at + 4));
            let (x0, y2) = (rd_f32(bytes, at), rd_f32(bytes, 2 * stride + at + 4));
            if x1 == x0 && y1 == y2 {
                return 1;
            }
            let (x2, y0) = (rd_f32(bytes, 2 * stride + at), rd_f32(bytes, at + 4));
            if x1 == x2 && y1 == y0 {
                return 1;
            }
            let c0 = (x0 == x1 && y0 == y2) || (x0 == x2 && y0 == y1);
            let c2 = (x2 == x0 && y2 == y1) || (x2 == x1 && y2 == y0);
            match (c0, c2) {
                (true, false) => 0,
                (false, true) => 2,
                _ => 1,
            }
        };
        let rect_count = staged.len() / (3 * stride);
        let mut out = Vec::with_capacity(rect_count * 6 * stride);
        for r in 0..rect_count {
            let bytes = &staged[r * 3 * stride..(r + 1) * 3 * stride];
            let corner = corner_of(bytes);
            let (pi, qi) = match corner {
                0 => (1, 2),
                1 => (0, 2),
                _ => (0, 1),
            };
            let (p, q) = (v(bytes, stride, pi), v(bytes, stride, qi));
            let c = v(bytes, stride, corner);
            // Emit (v0, v1, v2, v0, v2) and then the fourth corner by
            // patching the output tail in place: no scratch copy of the
            // fourth vertex. Degenerate rectangles still emit all six
            // vertices and still recompute the fourth, because
            // `x + x - x` is not a byte identity for -0/NaN/infinity,
            // so there is no early skip for them.
            out.extend_from_slice(v(bytes, stride, 0));
            out.extend_from_slice(v(bytes, stride, 1));
            out.extend_from_slice(v(bytes, stride, 2));
            out.extend_from_slice(v(bytes, stride, 0));
            out.extend_from_slice(v(bytes, stride, 2));
            out.extend_from_slice(v(bytes, stride, 0));
            let fourth_at = out.len() - stride;
            apply_plan(stack_plan, p, q, c, &mut out[fourth_at..]);
            if !spill_plan.is_empty() {
                apply_plan(&spill_plan, p, q, c, &mut out[fourth_at..]);
            }
        }
        Some(out)
    }

    fn phoenix_v44_draw_explicit(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &mut GuestMemory,
        device: GraphicsHandle,
        count: u32,
        first: u32,
        indexed: Option<(u32, i32)>,
    ) -> Result<(), GraphicsError> {
        let ptr: *mut GuestMemory = memory;
        self.phoenix_v44_draw_explicit_impl(st, entry, &*memory, ptr, device, count, first, indexed)
    }

    fn phoenix_v44_draw_explicit_ro(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
        device: GraphicsHandle,
        count: u32,
        first: u32,
        indexed: Option<(u32, i32)>,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v44_draw_explicit_impl(
            st,
            entry,
            memory,
            std::ptr::null_mut(),
            device,
            count,
            first,
            indexed,
        )
    }

    /// `memory_mut` is non-null only on the Live submit path. SAFETY for
    /// callers: the pointer is derived from the caller's exclusive
    /// `&mut GuestMemory`; all reads through `memory` complete before
    /// the commit writes through this pointer, and no shared reference
    /// derived from either is held across a write.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v44_draw_explicit_impl(
        &mut self,
        st: &mut PhoenixV36ExecState,
        entry: &Rdna2PipelineEntry,
        memory: &GuestMemory,
        memory_mut: *mut GuestMemory,
        device: GraphicsHandle,
        count: u32,
        first: u32,
        indexed: Option<(u32, i32)>,
    ) -> Result<(), GraphicsError> {
        let plan = entry
            .phoenix_v44
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let abi = entry.abi.as_ref().ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != device || count == 0 || count % 3 != 0 || count > 65535 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let vb = abi
            .vertex_buffers
            .first()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let stride = vb.stride as usize;
        if stride == 0 || st.vertex_stride < stride {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let vh = st
            .vertex_resource
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let vr = self
            .resources
            .get(&vh)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vr.device != device
            || vr.desc.dimension != ResourceDimension::Buffer
            || st.target_handle == Some(vh)
            || (vr.state.0 != 0
                && (vr.state.0 & !READ_STATES != 0
                    || vr.state.0 & ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0 == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // Gather into the exact-sized staging buffer. The non-indexed path
        // streams the id range directly instead of materialising an `ids`
        // Vec (same reads, same order, same checked end); the indexed path
        // still resolves every index before copying any vertex, so its
        // error order is unchanged.
        let vertices = if let Some((start, base)) = indexed {
            let (ih, offset, format) = st
                .index_buffer
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            let ir = self
                .resources
                .get(&ih)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if ir.device != device
                || ir.desc.dimension != ResourceDimension::Buffer
                || st.target_handle == Some(ih)
                || (ir.state.0 != 0
                    && (ir.state.0 & !READ_STATES != 0
                        || ir.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let mut ids = Vec::with_capacity(count as usize);
            for t in 0..count / 3 {
                ids.extend(Self::resolve_triangle_indices(
                    memory,
                    (ir, offset, format),
                    (
                        start
                            .checked_add(t * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?,
                        base,
                    ),
                )?);
            }
            let n = (count as usize)
                .checked_mul(stride)
                .filter(|n| *n <= 64 * 1024 * 1024)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let mut vertices = vec![0; n];
            for (id, dest) in ids.into_iter().zip(vertices.chunks_exact_mut(stride)) {
                let off = id
                    .checked_mul(st.vertex_stride)
                    .and_then(|n| n.checked_add(st.vertex_offset))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                Self::read_resource(vr, memory, off, dest)?;
            }
            vertices
        } else {
            let end = first
                .checked_add(count)
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let n = (count as usize)
                .checked_mul(stride)
                .filter(|n| *n <= 64 * 1024 * 1024)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let mut vertices = vec![0; n];
            for (i, dest) in (first..end).zip(vertices.chunks_exact_mut(stride)) {
                let off = (i as usize)
                    .checked_mul(st.vertex_stride)
                    .and_then(|n| n.checked_add(st.vertex_offset))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                Self::read_resource(vr, memory, off, dest)?;
            }
            vertices
        };
        // Rectangle lists: complete each three-vertex rectangle to two
        // triangles in the staged (input-space) bytes. The hardware
        // completes the fourth corner from vertex-shader outputs; input
        // space is the same for shaders linear in their inputs (the
        // full-screen and tiled-lighting rectangles this pipeline shape
        // is used for). Unknown attribute components keep vertex 0's bytes.
        let mut draw_count = count;
        let vertices = if plan.topology == crate::pipeline_stream::PrimitiveTopology::RectList {
            let expanded = Self::expand_rect_vertices(&vertices, stride, &abi.vertex_attributes)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            draw_count = count
                .checked_mul(2)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            static RECT_SEQ: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let seq = RECT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if seq <= 3 || seq % 120 == 0 {
                eprintln!(
                    "[PHOENIX-RECT] seq={seq} expanded {count} rectangle vertices into {draw_count} triangle-list vertices"
                );
            }
            expanded
        } else {
            vertices
        };
        let vertices = [AbiBufferStream {
            slot: 0,
            bytes: vertices,
        }];
        let constants = self
            .phoenix_v44_constants(st, plan, device, memory)
            .map_err(|e| phoenix_v64_draw_error("live constant views", e))?;
        let sampled = self
            .phoenix_v46_sampled(st, plan, device, memory, &constants)
            .map_err(|e| phoenix_v64_draw_error("live sampled views", e))?;
        let mut textures = Vec::with_capacity(sampled.len());
        let mut samplers = Vec::with_capacity(sampled.len());
        for (t, s, format, w, h, bytes, hash, desc) in &sampled {
            textures.push(PhoenixV44ResolvedTexture {
                visibility: 5,
                slot: *t,
                format: *format,
                width: *w,
                height: *h,
                bytes,
                content_hash: *hash,
            });
            samplers.push(PhoenixV44ResolvedSampler {
                visibility: 5,
                slot: *s,
                desc,
            });
        }
        let (w, h) = st.viewport;
        let color_bpp = crate::graphics_pipeline::phoenix_v36_6_color_bpp(plan.color)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let total = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(color_bpp))
            .filter(|n| *n > 0 && *n <= 128 * 1024 * 1024)
            .ok_or(GraphicsError::InvalidViewport)?;
        if st.scissor.is_some_and(|r| r != (0, 0, w as i32, h as i32)) {
            return Err(GraphicsError::Unsupported("V44 non-full scissor"));
        }
        let depth = self.phoenix_v368_depth_for_draw(
            st.depth_target,
            device,
            plan.depth,
            [
                plan.depth_state[0],
                u32::from(
                    plan.depth_state[1] != 0
                        || (plan.stencil[0] != 0
                            && plan.stencil[2] != 0
                            && plan.stencil[3..6].iter().any(|&op| op != 1)),
                ),
            ],
            st.viewport,
            memory,
        )?;
        let target = st
            .target_handle
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        let (prepared, prepared_desc) = match entry.compiled.as_ref() {
            Some(c) => (c.prepared.as_ref(), c.prepared_desc.as_ref()),
            None => (None, None),
        };
        let renderer = self
            .phoenix_v44_renderer
            .clone()
            .ok_or(GraphicsError::NativeMetalRequired)?;
        let invoke = |initial: Option<&[u8]>, additional: &[&[u8]]| {
            renderer(&PhoenixV44Draw {
                prepared,
                prepared_desc,
                vertex_buffers: &vertices,
                constant_buffers: &constants,
                textures: &textures,
                samplers: &samplers,
                vertex_count: draw_count,
                viewport: st.viewport,
                initial,
                additional,
                clear: st.clear_color,
                depth: depth.as_ref(),
                depth_state: plan.depth_state,
                stencil: plan.stencil,
                stencil_reference: st.stencil_reference,
            })
        };
        let render = |initial: Option<&[u8]>| {
            let mut outputs = invoke(initial, &[])?;
            if outputs.len() != 1 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Ok(outputs.remove(0))
        };
        if !plan.additional_formats.is_empty() || st.additional[0].is_some() {
            let viewport = st.viewport;
            let clear = st.clear_color;
            let stencil_reference = st.stencil_reference;
            // SAFETY: see phoenix_v44_draw_explicit_impl doc; all reads
            // through `memory` above completed before this commit.
            let memory_mut_ref = (!memory_mut.is_null()).then(|| unsafe { &mut *memory_mut });
            return self.render_color_set_with_guest_memory(
                st,
                device,
                target,
                plan.color,
                &plan.additional_formats,
                memory_mut_ref,
                |seeds| {
                    renderer(&PhoenixV44Draw {
                        prepared,
                        prepared_desc,
                        vertex_buffers: &vertices,
                        constant_buffers: &constants,
                        textures: &textures,
                        samplers: &samplers,
                        vertex_count: draw_count,
                        viewport,
                        initial: Some(seeds[0]),
                        additional: &seeds[1..],
                        clear,
                        depth: depth.as_ref(),
                        depth_state: plan.depth_state,
                        stencil: plan.stencil,
                        stencil_reference,
                    })
                },
            );
        } else if plan.color == 87 {
            let r = self.phoenix_v370_color_entry(target, 87)?;
            if r.device != device
                || r.state != ResourceStates::RENDER_TARGET
                || r.phoenix_v368_clear_mask & 4 == 0
                || (r.desc.width, r.desc.height) != (w, h)
                || (!memory.cxxviii_is_physical_span(r.desc.base, r.desc.bytes)
                    && memory
                        .clxxvii_sparse_backing(r.desc.base, r.desc.bytes)
                        .is_none())
                || self.phoenix_v16_msaa.iter().any(|(key, x)| {
                    *key != target && x.device == device && x.desc.base == r.desc.base
                })
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let token = r.token.clone();
            let initial = self
                .phoenix_v369_alpha_read
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?(&token)?;
            if initial.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let pixels = render(Some(&initial))?;
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            self.phoenix_v370_bgra_write
                .as_ref()
                .ok_or(GraphicsError::NativeMetalRequired)?(&token, &pixels)?;
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
            static V44_BGRA_SEQ: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let seq = V44_BGRA_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if seq <= 3 || seq % 120 == 0 {
                eprintln!(
                    "[PHOENIX-V44-BGRA] seq={seq} completed vertices={count} changed={}",
                    pixels != initial
                );
            }
        } else if plan.color != 28 {
            // Raw-format targets (10/24/29/61/91): byte-exact writeback
            // without the RGBA8 presentable commit. The target must
            // carry the plan's DXGI format (loud reject otherwise).
            let pixels = {
                let r = self
                    .resources
                    .get(&target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != device
                    || r.dxgi_format != plan.color
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.desc.dimension != ResourceDimension::Texture2D
                    || r.desc.depth_or_array_size != 1
                    || r.desc.mip_levels != 1
                    || r.desc.width != w as u64
                    || r.desc.height as usize != h
                    || r.data.len() != total
                    || r.guest_backing_addr.is_some()
                    || self.swizzle_modes.contains_key(&target)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                render((!st.pending_clear).then_some(r.data.as_slice()))?
            };
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let r = self
                .resources
                .get_mut(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            r.data.copy_from_slice(&pixels);
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
        } else {
            let r = self
                .resources
                .get(&target)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if r.device != device
                || r.dxgi_format != 28
                || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                || r.state != ResourceStates::RENDER_TARGET
                || r.desc.dimension != ResourceDimension::Texture2D
                || r.desc.depth_or_array_size != 1
                || r.desc.mip_levels != 1
                || r.desc.width != w as u64
                || r.desc.height as usize != h
                || r.data.len() != total
                || r.guest_backing_addr.is_some()
                || self.swizzle_modes.contains_key(&target)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let pixels = render((!st.pending_clear).then_some(r.data.as_slice()))?;
            if pixels.len() != total {
                return Err(GraphicsError::InvalidDescriptor);
            }
            Self::phoenix_v36_commit_draw(
                &mut self.resources,
                st.viewport,
                st.scissor,
                st.clear_color,
                st.target_handle,
                &mut st.rendered_output,
                &mut st.pending_clear,
                &pixels,
                &vec![true; w * h],
            )?;
        }
        st.draw_count += 1;
        static V44_DRAW_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = V44_DRAW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 3 || seq % 120 == 0 {
            eprintln!(
                "[PHOENIX-V44-DRAW] seq={seq} completed native draw vertices={count} indexed={} color={} textures={}",
                indexed.is_some(),
                plan.color,
                textures.len()
            );
        }
        Ok(())
    }
}
