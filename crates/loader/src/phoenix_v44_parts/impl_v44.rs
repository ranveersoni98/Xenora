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
                    // the 8-dword sampled-textured SRVs the texture plan
                    // consumes. Provenance is the matching table root plus
                    // the native slot computation; the quad is bound as a
                    // scalar-buffer snapshot like a table CBV, and draw-time
                    // resolution checks the actual heap descriptor kind at
                    // this slot (a texture SRV there rejects).
                    //
                    // V88 (the GDK reference oracle, emit/lower.rs used_kind +
                    // heap_index): binding identity is (table root, SGPR,
                    // table_offset_dwords) only. RTS0 space-1 registers and
                    // FSSM used-record registers are different numberings, so
                    // revalidating the register against declared ranges
                    // refused every pipeline of this shape (record 80: 661x;
                    // splash root declares only a CBV range, no kind-0
                    // range exists to match). Draw-time heap-kind checks
                    // remain the enforcement point.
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
                        return Err(phoenix_v88_invalid(
                            "buf-srv-not-table",
                            format!(
                                "stage={} register={} root_slot={} binding={:?}",
                                record.slot, u.register, u.root_slot, p.binding
                            ),
                        ));
                    };
                    let r = phoenix_v46_matching_root(record, u)?;
                    if !matches!(r.words, 1 | 2) {
                        return Err(phoenix_v61_invalid());
                    }
                    let offset = match phoenix_v64_native_slot(
                        layout,
                        parameter,
                        u.table_offset_dwords,
                        visibility,
                        false,
                    ) {
                        Ok(offset) => offset,
                        Err(GraphicsError::InvalidDescriptor) => {
                            return Err(phoenix_v88_invalid(
                                "buf-srv-slot",
                                format!(
                                    "stage={} register={} dw={} visibility={} param_visibility={:?} ranges={:?}",
                                    record.slot,
                                    u.register,
                                    u.table_offset_dwords,
                                    visibility,
                                    p.visibility,
                                    ranges
                                ),
                            ));
                        }
                        Err(other) => return Err(other),
                    };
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
        // Stage planning below resolves each ABI entry against the root
        // signature (root constants, table CBVs, scalar buffers, texture and
        // sampler pairs) and `phoenix_v46_create_explicit` revalidates the
        // resulting bindings and stage ABIs. A blanket refusal of any ABI
        // carrying scalars, constant buffers or textures is therefore not a
        // capability boundary: it would refuse exactly the UI shape this
        // path was built for. Unsupported individual entries still fail
        // closed in the planner with their own named error.
        // Stage planning below resolves each ABI entry against the root
        // signature (root constants, table CBVs, scalar buffers, texture and
        // sampler pairs) and `phoenix_v46_create_explicit` revalidates the
        // resulting bindings and stage ABIs. A blanket refusal of any ABI
        // carrying scalars, constant buffers or textures is therefore not a
        // capability boundary: it would refuse exactly the UI shape this
        // path was built for. Unsupported individual entries still fail
        // closed in the planner with their own named error.
        if vs.slot != "VS" || ps.slot != "PS" {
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
        // PHOENIX_XBOX_IMMEDIATE_SAMPLER: proven immediate sampler quads
        // in the PS code, keyed by sampler SGPR quad.
        let p_immediate_samplers = xenora_shader::phoenix_immediate_sampler_words(pixel)
            .map_err(GraphicsError::Unsupported)?;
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
            &[],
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
            &p_immediate_samplers,
        )
        .map_err(|e| phoenix_v61_context("PS texture plan", ps, layout, e))?;
        if !pairs.is_empty() && texture_abi.is_empty() {
            eprintln!(
                "[PHOENIX-TEXTURE-PLAN-EMPTY] pairs={} census_used={} dynamic_srvs={} loads={} origins={} immediate_samplers={} root={root:?}",
                pairs.len(),
                ps_texture_record.used.len(),
                pdynamic_srvs.len(),
                ploads.len(),
                ps_texture_origins.len(),
                p_immediate_samplers.len(),
            );
        }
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
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V44-PSO] registered explicit pipeline handle={} color={color}",
                handle.to_u64()
            );
        }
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
        // Snapshot source selection mirrors presentation's live-guest
        // read (`presentation.rs`): the effective guest backing (bound
        // address, or a proven whole-resource mapping) is live-read;
        // only a resource with neither is read from its host shadow.
        // For buffers the proven-mapping arm never fires today
        // (`proven_mapped_guest_backing` is Texture2D-only), so this is
        // the bound address exactly as `read_resource` used, spelled
        // through the one shared definition instead of the field.
        // Capacity inside the read is `max(data.len(), shadow_len)`, so
        // a bind-dropped shadow (empty `data`, retained `shadow_len`)
        // still live-reads instead of erroring or zeroing.
        let backing = self.effective_guest_backing_addr(handle);
        let mut out = vec![0; window];
        Self::read_resource_with_backing(r, memory, offset, &mut out[..bytes as usize], backing)?;
        // Capped loud trace (wr109 follow-up): wr108/wr109 present
        // all-zero frames while draws execute, and the pixel shader
        // multiplies its interpolated colour by 16 bytes at CBV+0x20.
        // No log line recorded the constant bytes actually snapshotted,
        // so a zero tint could not be attributed to the guest bytes at
        // the CBV offset, the shadow, or a wrong source. This line
        // names all three for the next run; `tint` is the +0x20 window
        // when the snapshot covers it.
        {
            static SNAPSHOT_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let enabled =
                *SNAPSHOT_TRACE.get_or_init(|| std::env::var_os("XENORA_SLOT86_TRACE").is_some());
            if enabled {
                static SNAPSHOT_COUNT: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if SNAPSHOT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                    let copied = &out[..bytes as usize];
                    let nonzero = copied.iter().filter(|b| **b != 0).count();
                    let head = &copied[..copied.len().min(32)];
                    let tint = (copied.len() >= 48)
                        .then(|| format!("{:02x?}", &copied[32..48]))
                        .unwrap_or_else(|| "-".into());
                    let source = match backing {
                        Some(addr) => format!("backing@{addr:#x}"),
                        None => "shadow".into(),
                    };
                    eprintln!(
                        "[PHOENIX-V44-CBV-SNAPSHOT] resource={} offset={offset} bytes={bytes} nonzero={nonzero} source={source} first32={head:02x?} tint32_48=[{tint}] data_len={} shadow_len={}",
                        handle.id,
                        r.data.len(),
                        r.shadow_len,
                    );
                }
            }
        }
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
                Descriptor::TypedBufferSrv { resource, format, _offset, _element_count } => (
                    *resource,
                    *_offset,
                    u64::from(*_element_count)
                        .checked_mul(crate::graphics::typed_buffer_element_bytes(*format)?)?,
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
            // Diagnostic: name the binding being resolved so a draw-time
            // InvalidDescriptor can be attributed to one source (the last
            // binding logged before the reject). Trace-gated, throttled.
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static CONST_TRACE: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CONST_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                    eprintln!(
                        "[PHOENIX-V44-CONST] metal={} vis={} bytes={} source={:?}",
                        b.metal, b.visibility, b.bytes, b.source
                    );
                }
            }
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
                    // Diagnostic: a draw whose shader output is all zero can
                    // be explained by an all-zero constant slice. Name the
                    // first dwords so a black draw is attributable to the
                    // constants rather than to the shader. Trace-gated,
                    // throttled, read-only.
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static CONST_DATA: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if CONST_DATA.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            let head: Vec<u32> = slice.iter().take(8).copied().collect();
                            eprintln!(
                                "[PHOENIX-V44-CONST-DATA] vis={} parameter={} first={} words={} nonzero={} head={head:08x?}",
                                b.visibility,
                                parameter,
                                first,
                                slice.len(),
                                slice.iter().filter(|w| **w != 0).count(),
                            );
                        }
                    }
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
                        // Capacity is `max(data.len(), shadow_len)`, the
                        // same definition the snapshot read below uses
                        // (`read_resource_with_backing`): a bind-dropped
                        // shadow has empty `data` but the full logical
                        // span is guest-readable, so sizing the window
                        // from `data.len()` alone refused it outright.
                        let res = self
                            .resources
                            .get(&handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                        let capacity = (res.data.len() as u64).max(res.shadow_len);
                        let available =
                            u32::try_from(capacity.saturating_sub(off as u64).min(65536))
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
                    let d = self.resolve_binding(
                        &st.bindings,
                        RequiredBinding::Table {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        None,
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
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static CBV_ENTRY_TRACE: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        let trace_seq = CBV_ENTRY_TRACE
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if trace_seq < 64 {
                            let decoded = st.bindings.tables[parameter]
                                .and_then(|h| self.decode_gpu_descriptor_handle(h.0));
                            eprintln!(
                                "[PHOENIX-V44-CBV-ENTRY] parameter={parameter} srv_heap={:?} sampler_heap={:?} table_base={:?} decoded={decoded:?}",
                                st.bindings.srv_heap,
                                st.bindings.sampler_heap,
                                st.bindings.tables[parameter]
                            );
                            if let Some((h, idx)) = decoded {
                                let slot_kind = self
                                    .descriptor_heaps
                                    .get(&h.id)
                                    .map(|heap| match heap.slots.get(idx as usize) {
                                        Some(Descriptor::Cbv { size, .. }) => {
                                            format!("Cbv size={size}")
                                        }
                                        Some(Descriptor::Srv { .. }) => "Srv".into(),
                                        Some(Descriptor::NullCbv) => "NullCbv".into(),
                                        Some(other) => format!("{other:?}"),
                                        None => "EMPTY".into(),
                                    })
                                    .unwrap_or_else(|| "no-heap".into());
                                let mut rec = [0u8; 32];
                                let read_ok = self
                                    .descriptor_heaps
                                    .get(&h.id)
                                    .and_then(|heap| heap.cpu_base)
                                    .map(|base| {
                                        memory
                                            .read_bytes(
                                                base + u64::from(idx) * 32,
                                                &mut rec,
                                            )
                                            .is_ok()
                                    })
                                    .unwrap_or(false);
                                eprintln!(
                                    "[PHOENIX-V44-CBV-SLOT] heap={} slot={} host={} read_ok={} record={rec:02x?}",
                                    h.id, idx, slot_kind, read_ok
                                );
                                if let Some(heap1047) = self
                                    .descriptor_heaps
                                    .get(&1047)
                                {
                                    eprintln!(
                                        "[PHOENIX-V44-CBV-1047] slot18={:?}",
                                        heap1047.slots.get(18)
                                    );
                                }
                                {
                                    let mut shown = 0usize;
                                    for heap in self.descriptor_heaps.values() {
                                        for slot_idx in 0..heap.slots.len() {
                                            if let Some(slot @ Descriptor::Cbv { .. }) =
                                                heap.slots.get(slot_idx)
                                            {
                                                if shown < 64 {
                                                    eprintln!(
                                                        "[PHOENIX-V44-CBV-ANY] heap={} slot={} {slot:?}",
                                                        heap.handle.id, slot_idx
                                                    );
                                                }
                                                shown += 1;
                                            }
                                        }
                                    }
                                    eprintln!("[PHOENIX-V44-CBV-ANY-COUNT] total={shown}");
                                }
                                if let Some(cpu_base) = self
                                    .descriptor_heaps
                                    .get(&h.id)
                                    .and_then(|heap| heap.cpu_base)
                                {
                                    for near in idx.saturating_sub(8192)..idx + 8192 {
                                        let mut crec = [0u8; 32];
                                        if memory
                                            .read_bytes(
                                                cpu_base + u64::from(near) * 32,
                                                &mut crec,
                                            )
                                            .is_ok()
                                            && crec[12..16] == [0x3c, 0x40, 0x02, 0x00]
                                        {
                                            eprintln!(
                                                "[PHOENIX-V44-CBV-TAG] heap={} slot={} record={crec:02x?}",
                                                h.id, near
                                            );
                                        }
                                    }
                                    for near in idx.saturating_sub(2)..idx + 18 {
                                        let mut nrec = [0u8; 32];
                                        if memory
                                            .read_bytes(
                                                cpu_base + u64::from(near) * 32,
                                                &mut nrec,
                                            )
                                            .is_ok()
                                            && !nrec.iter().all(|b| *b == 0)
                                        {
                                            eprintln!(
                                                "[PHOENIX-V44-CBV-NEAR] heap={} slot={} record={nrec:02x?}",
                                                h.id, near
                                            );
                                        }
                                    }
                                }
                            }
                            if trace_seq == 0 {
                                for heap in self.descriptor_heaps.values() {
                                    eprintln!(
                                        "[PHOENIX-V44-CBV-POOL] heap={} range_base={:?} len={} cpu_base={:?} type={:?}",
                                        heap.handle.id,
                                        heap.range_base,
                                        heap.slots.len(),
                                        heap.cpu_base,
                                        heap.heap_type
                                    );
                                }
                            }
                        }
                    }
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
                    let d = self.resolve_binding(
                        &st.bindings,
                        RequiredBinding::Table {
                            parameter,
                            descriptor_offset: table_offset
                                .ok_or(GraphicsError::InvalidDescriptor)?,
                        },
                        None,
                    )?;
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static CBV_TRACE: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if CBV_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            let kind = match &d {
                                Descriptor::Cbv { size, .. } => format!("Cbv size={size}"),
                                Descriptor::Srv { .. } => "Srv".into(),
                                Descriptor::Sampler(_) => "Sampler".into(),
                                other => format!("{other:?}"),
                            };
                            eprintln!(
                                "[PHOENIX-V44-CBV] parameter={parameter} heap={heap_id} table_base={:?} desc={kind}",
                                st.bindings.tables[parameter]
                            );
                        }
                    }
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
            // Diagnostic: attribute a uniformly-black V44 draw to the bytes
            // actually handed to Metal for each bound stream. Covers root
            // constants, direct CBVs and table CBVs alike; trace-gated,
            // read-only and capped.
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static BIND_DATA: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if BIND_DATA.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                    let nonzero = bytes
                        .chunks_exact(4)
                        .filter(|w| w.iter().any(|byte| *byte != 0))
                        .count();
                    let head: Vec<u32> = bytes
                        .chunks_exact(4)
                        .take(8)
                        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                        .collect();
                    eprintln!(
                        "[PHOENIX-V44-BIND-DATA] slot={} vis={} bytes={} source={:?} nonzero={} head={head:08x?}",
                        b.metal,
                        b.visibility,
                        b.bytes,
                        b.source,
                        nonzero
                    );
                }
            }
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
            let d = self.resolve_binding(
                &st.bindings,
                RequiredBinding::Table {
                    parameter,
                    descriptor_offset: slot,
                },
                None,
            )?;
            let Descriptor::Cbv {
                resource,
                offset: view,
                size,
            } = d
            else {
                return Err(GraphicsError::InvalidDescriptor);
            };
            if size == 0 || size < required_bytes || b.bytes != 65536 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Size the window from the resolved descriptor extent instead
            // of rejecting views over 64 KiB: the window covers every
            // required byte (`size >= required_bytes` above) plus the
            // legacy 64 KiB slack, but never the whole view, so an
            // oversize guest CBV does not force an unbounded per-draw
            // copy. At or below 64 KiB this is exactly the old window
            // (copy `size`, zero-padded to 65536); a read outside the
            // resource still fails loud in `phoenix_v44_buffer_window`.
            let window_len = (required_bytes as usize).max(65536);
            let copy_bytes = (size as usize).min(window_len);
            let window = self.phoenix_v44_buffer_window(
                memory,
                device,
                resource,
                usize::try_from(view).map_err(|_| GraphicsError::InvalidDescriptor)?,
                u32::try_from(copy_bytes).map_err(|_| GraphicsError::InvalidDescriptor)?,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
                window_len,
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
                        "[PHOENIX-V66-DYNAMIC-DRAW] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot} size={size} window={window_len} copy={copy_bytes}"
                    );
                }
            }
            streams[i].bytes = window;
        }
        Ok(streams)
    }

    /// Expand triangle-strip vertex ids to triangle-list ids via
    /// `triangle_strip_positions`: raw ids `[a, b, c, d, ...]` become
    /// `[a, b, c, c, b, d, ...]`. Fewer than three ids expand to none.
    /// Repeated ids (degenerate strip seams) stay repeated, so seam
    /// triangles remain degenerate in the list.
    fn expand_strip_vertex_ids(ids: &[usize]) -> Vec<usize> {
        // Draw callers cap the raw count at 65535 before staging; a
        // longer slice would map only its first `u32::MAX` ids.
        let count = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(ids.len().saturating_sub(2) * 3);
        for [a, b, c] in triangle_strip_positions(count) {
            out.push(ids[a as usize]);
            out.push(ids[b as usize]);
            out.push(ids[c as usize]);
        }
        out
    }

    /// Decode one index from the bound view and apply the signed base
    /// vertex (single-index form of `resolve_triangle_indices`, for
    /// triangle-strip staging, which resolves every raw index before
    /// expanding or copying any vertex).
    fn resolve_single_index(
        memory: &GuestMemory,
        (index_res, index_offset, format): (&GraphicsResource, usize, IndexFormat),
        (at, base_vertex): (u32, i32),
    ) -> Result<usize, GraphicsError> {
        let size = format.size();
        let mut raw = [0u8; 4];
        let first = (at as usize)
            .checked_mul(size)
            .and_then(|bytes| bytes.checked_add(index_offset))
            .ok_or(GraphicsError::IndexOutOfRange)?;
        Self::read_resource(index_res, memory, first, &mut raw[..size])?;
        let index = match format {
            IndexFormat::R16Uint => u32::from(u16::from_le_bytes(raw[..2].try_into().unwrap())),
            IndexFormat::R32Uint => u32::from_le_bytes(raw),
        };
        usize::try_from(i64::from(index) + i64::from(base_vertex))
            .map_err(|_| GraphicsError::IndexOutOfRange)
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

    /// Loud, capped trace for a V44 draw that resolved its constant
    /// (and sampled) views but then failed before completing. On the
    /// wr105 fault the last line before `InvalidDescriptor` was the
    /// CBV resolution, with no sampled-fail, draw-reject or completion
    /// trace in between, so every silent post-resolution exit in
    /// `phoenix_v44_draw_explicit_impl` names itself here. The error
    /// itself is returned unchanged by every caller.
    fn phoenix_v44_postconst_fail_trace(check: &str, detail: String) {
        static TRACE_COUNT: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        if TRACE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
            eprintln!("[PHOENIX-V44-POSTCONST-FAIL] check={check} {detail}");
        }
    }

    /// Capped hash of one V44 render output (the V44 analogue of the
    /// V36-only `PHOENIX-DIAG-DRAW-CONTENT`): varied output here means
    /// the draw itself produced content and any black frame is
    /// downstream (commit/present); uniform output here localises the
    /// loss to staging, depth, blend or sampling upstream.
    fn phoenix_v44_pixels_trace(pixels: &[u8], color: u32, vertices: u32) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq > 6 && seq % 120 != 0 {
            return;
        }
        let mut varied = false;
        let mut nonzero = 0usize;
        let hash = crate::graphics::zero_frame_hash(pixels).unwrap_or_else(|| {
            if let Some(first) = pixels.get(..4) {
                for p in pixels.chunks_exact(4) {
                    varied |= p != first;
                    nonzero += usize::from(p.iter().any(|&b| b != 0));
                }
            }
            pixels.iter().fold(0xcbf29ce484222325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            })
        });
        eprintln!(
            "[PHOENIX-V44-DRAW-CONTENT] seq={seq} color={color} vertices={vertices} hash={hash:016x} varied={varied} nonzero_texels={nonzero} first_texel={:?} bytes={}",
            pixels.get(..4),
            pixels.len()
        );
    }

    /// Admission for the single-target presentable RGBA8 (DXGI 28)
    /// branch of `phoenix_v44_draw_explicit_impl`. Mirrors the
    /// predecessor V36 single-target guard in
    /// `phoenix_v36_draw_pulling` (pipelines.rs): a guest-backed
    /// target is admitted because the branch only seeds the renderer
    /// from the host shadow and commits through
    /// `phoenix_v36_commit_draw`, which materializes a dropped
    /// shadow before writing the frame into it; a render-produced
    /// plane is then presented from that shadow (presentation never
    /// substitutes guest bytes for a render-produced resource).
    /// Capacity is `max(data.len(), shadow_len)`, so a bind-dropped
    /// shadow (empty `data`, full `shadow_len`) is admitted with a
    /// zero seed exactly as the predecessor admitted it, while a
    /// target whose logical shadow is genuinely short still refuses.
    /// The wr106 fault was this guard rejecting resource 1036 (every
    /// term passing except a former `guest_backing_addr.is_some()`
    /// term that the predecessor never had).
    fn phoenix_v44_color28_target_ok(
        r: &GraphicsResource,
        device: GraphicsHandle,
        viewport: (usize, usize),
        total: usize,
        swizzled: bool,
    ) -> bool {
        r.device == device
            && r.dxgi_format == 28
            && r.texture_format == Some(TextureFormat::Rgba8Unorm)
            && r.state == ResourceStates::RENDER_TARGET
            && r.desc.dimension == ResourceDimension::Texture2D
            && r.desc.depth_or_array_size == 1
            && r.desc.mip_levels == 1
            && r.desc.width == viewport.0 as u64
            && r.desc.height as usize == viewport.1
            && (r.data.len() as u64).max(r.shadow_len) as usize >= total
            && !swizzled
    }

    /// Admission for the retained-token (MSAA-registry) form of the
    /// color28 branch below. Placed resources created through
    /// `create_phoenix_v16_msaa` live only in `phoenix_v16_msaa`, never
    /// in `resources`, so the ordinary-resource lookup above cannot
    /// admit them; the predecessor V36 retained RGBA path
    /// (`phoenix_v36_draw_pulling`, pipelines.rs) admits the same
    /// shape from that registry. Terms mirror that predecessor
    /// (device, format 28 from the placement clear word, single
    /// sample, one mip, viewport extent, full capacity, live placed
    /// span) plus the byte-exact token read/write callbacks' own
    /// 4096-per-dimension bound (`phoenix_v370_read_color` /
    /// `phoenix_v370_write_bgra` refuse larger textures), so an
    /// over-bound token refuses here with a trace instead of failing
    /// inside the backend. `span_ok` is the caller's physical-span
    /// or sparse-backing proof for the placement, kept as a parameter
    /// so this predicate stays pure like its sibling above. The
    /// wr108 fault was this shape reaching the branch: resource
    /// 27800 (3840x2160, format 28) existed only as a retained token,
    /// `resources.get` missed, and the silent `InvalidResourceHandle`
    /// killed the guest thread.
    fn phoenix_v44_color28_msaa_target_ok(
        e: &PhoenixV16MsaaEntry,
        device: GraphicsHandle,
        viewport: (usize, usize),
        total: usize,
        swizzled: bool,
        span_ok: bool,
    ) -> bool {
        e.device == device
            && u32::from_le_bytes(e.desc.clear[..4].try_into().unwrap()) == 28
            && !e.desc.depth
            && e.desc.samples == 1
            && e.desc.mip_levels == 1
            && e.desc.width == viewport.0
            && e.desc.height == viewport.1
            && e.desc.bytes as usize >= total
            && viewport.0 <= 4096
            && viewport.1 <= 4096
            && span_ok
            && !swizzled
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
        // Console list topology 5 (triangle strip) arrives with its
        // raw vertex/index count and expands to `(count - 2) * 3`
        // list vertices at staging below; every other topology keeps
        // the complete-triangle count gate. The expanded count is
        // held to the same 65535 cap as a list count.
        let strip = st.primitive_topology == 5;
        if entry.device != device
            || count == 0
            || count > 65535
            || (!strip && count % 3 != 0)
            || (strip && count < 3)
            || (strip && (count - 2).checked_mul(3).is_none_or(|n| n > 65535))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if strip && plan.topology == crate::pipeline_stream::PrimitiveTopology::RectList {
            return Err(GraphicsError::Unsupported(
                "V44 triangle-strip with RectList pipeline",
            ));
        }
        let out_count = if strip { (count - 2) * 3 } else { count };
        let vb = abi
            .vertex_buffers
            .first()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let stride = vb.stride as usize;
        if stride == 0 || st.vertex_stride < stride {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let vh = st.vertex_resource.ok_or_else(|| {
            Self::phoenix_v44_postconst_fail_trace(
                "vertex_resource_unbound",
                format!(
                    "target={:?} viewport={:?} color={} count={count}",
                    st.target_handle, st.viewport, plan.color
                ),
            );
            GraphicsError::InvalidResourceHandle
        })?;
        let vr = self.resources.get(&vh).ok_or_else(|| {
            Self::phoenix_v44_postconst_fail_trace(
                "vertex_resource_missing",
                format!(
                    "vertex={vh:?} target={:?} viewport={:?} color={}",
                    st.target_handle, st.viewport, plan.color
                ),
            );
            GraphicsError::InvalidResourceHandle
        })?;
        if vr.device != device
            || vr.desc.dimension != ResourceDimension::Buffer
            || st.target_handle == Some(vh)
            || (vr.state.0 != 0
                && (vr.state.0 & !READ_STATES != 0
                    || vr.state.0 & ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0 == 0))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // Gather into the exact-sized staging buffer. Packed non-indexed
        // lists can copy a contiguous host shadow in one pass. Guest
        // reads retain their original boundaries and order. The indexed
        // path still resolves every index before copying any vertex, so its
        // error order is unchanged. Strip draws (either path) resolve
        // every raw id, expand it with `expand_strip_vertex_ids`, then
        // copy in expanded order (same reads per id, duplicates re-read).
        let vertices = if let Some((start, base)) = indexed {
            let (ih, offset, format) = st.index_buffer.ok_or_else(|| {
                Self::phoenix_v44_postconst_fail_trace(
                    "index_buffer_unbound",
                    format!(
                        "target={:?} viewport={:?} color={} count={count}",
                        st.target_handle, st.viewport, plan.color
                    ),
                );
                GraphicsError::InvalidResourceHandle
            })?;
            let ir = self.resources.get(&ih).ok_or_else(|| {
                Self::phoenix_v44_postconst_fail_trace(
                    "index_resource_missing",
                    format!(
                        "index={ih:?} target={:?} viewport={:?} color={}",
                        st.target_handle, st.viewport, plan.color
                    ),
                );
                GraphicsError::InvalidResourceHandle
            })?;
            if ir.device != device
                || ir.desc.dimension != ResourceDimension::Buffer
                || st.target_handle == Some(ih)
                || (ir.state.0 != 0
                    && (ir.state.0 & !READ_STATES != 0
                        || ir.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let ids = if strip {
                let mut raw_ids = Vec::with_capacity(count as usize);
                for k in 0..count {
                    raw_ids.push(Self::resolve_single_index(
                        memory,
                        (ir, offset, format),
                        (
                            start
                                .checked_add(k)
                                .ok_or(GraphicsError::IndexOutOfRange)?,
                            base,
                        ),
                    )?);
                }
                Self::expand_strip_vertex_ids(&raw_ids)
            } else {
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
                ids
            };
            let n = (out_count as usize)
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
        } else if strip {
            let end = first
                .checked_add(count)
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let raw_ids: Vec<usize> = (first..end).map(|i| i as usize).collect();
            let ids = Self::expand_strip_vertex_ids(&raw_ids);
            let n = (out_count as usize)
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
            if vr.guest_backing_addr.is_none() && st.vertex_stride == stride {
                // Without backing, read_resource requires actual shadow
                // bytes even when shadow_len advertises a larger capacity.
                let start = (first as usize)
                    .checked_mul(stride)
                    .and_then(|n| n.checked_add(st.vertex_offset))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                vr.data
                    .get(start..)
                    .and_then(|bytes| bytes.get(..n))
                    .ok_or(GraphicsError::IndexOutOfRange)?
                    .to_vec()
            } else {
                let mut vertices = vec![0; n];
                for (i, dest) in (first..end).zip(vertices.chunks_exact_mut(stride)) {
                    let off = (i as usize)
                        .checked_mul(st.vertex_stride)
                        .and_then(|n| n.checked_add(st.vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    Self::read_resource(vr, memory, off, dest)?;
                }
                vertices
            }
        };
        // Rectangle lists: complete each three-vertex rectangle to two
        // triangles in the staged (input-space) bytes. The hardware
        // completes the fourth corner from vertex-shader outputs; input
        // space is the same for shaders linear in their inputs (the
        // full-screen and tiled-lighting rectangles this pipeline shape
        // is used for). Unknown attribute components keep vertex 0's bytes.
        let mut draw_count = out_count;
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
            .map_err(|e| {
                Self::phoenix_v44_postconst_fail_trace(
                    "constants",
                    format!(
                        "err={e:?} target={:?} viewport={:?} color={} depth={}",
                        st.target_handle, st.viewport, plan.color, plan.depth
                    ),
                );
                phoenix_v64_draw_error("live constant views", e)
            })?;
        let sampled = self
            .phoenix_v46_sampled(st, plan, device, memory, &constants)
            .map_err(|e| {
                Self::phoenix_v44_postconst_fail_trace(
                    "sampled",
                    format!(
                        "err={e:?} target={:?} viewport={:?} color={} depth={}",
                        st.target_handle, st.viewport, plan.color, plan.depth
                    ),
                );
                phoenix_v64_draw_error("live sampled views", e)
            })?;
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
            .ok_or_else(|| {
                Self::phoenix_v44_postconst_fail_trace(
                    "color_bpp",
                    format!("color={} viewport={:?}", plan.color, st.viewport),
                );
                GraphicsError::InvalidDescriptor
            })?;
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
        )
        .map_err(|e| {
            Self::phoenix_v44_postconst_fail_trace(
                "depth_for_draw",
                format!(
                    "err={e:?} plan_depth={} depth_target={:?} depth_state={:?} stencil={:?} viewport={:?} target={:?}",
                    plan.depth, st.depth_target, plan.depth_state, plan.stencil, st.viewport, st.target_handle
                ),
            );
            e
        })?;
        let target = st.target_handle.ok_or_else(|| {
            Self::phoenix_v44_postconst_fail_trace(
                "target_handle_unbound",
                format!(
                    "viewport={:?} color={} depth={} depth_target={:?}",
                    st.viewport, plan.color, plan.depth, st.depth_target
                ),
            );
            GraphicsError::InvalidResourceHandle
        })?;
        let (prepared, prepared_desc) = match entry.compiled.as_ref() {
            Some(c) => (c.prepared.as_ref(), c.prepared_desc.as_ref()),
            None => (None, None),
        };
        // Capped draw-input trace: the wr110 log proved the sampled
        // texture and PS tint but logged no VB bytes, bound IA state,
        // depth state or blend state for this draw, so UV collapse,
        // depth rejection and a zero write mask were indistinguishable
        // from the log alone. Decodes the first three staged (post-RECT)
        // vertices through the pipeline ABI attributes.
        {
            static V44_INPUT_SEQ: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let seq = V44_INPUT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if seq <= 4 || seq % 120 == 0 {
                use xenora_shader::VertexFormat;
                let staged = &vertices[0].bytes;
                let mut decoded = String::new();
                for vi in 0..(draw_count as usize).min(3) {
                    let base = vi * stride;
                    if base + stride > staged.len() {
                        break;
                    }
                    let v = &staged[base..base + stride];
                    let mut parts = String::new();
                    for attr in abi
                        .vertex_attributes
                        .iter()
                        .filter(|a| a.buffer == 0)
                    {
                        let at = attr.offset as usize;
                        let width = attr.format.byte_width() as usize;
                        if at + width > stride {
                            continue;
                        }
                        let raw = &v[at..at + width];
                        let value = match attr.format {
                            VertexFormat::Float32
                            | VertexFormat::Float32x2
                            | VertexFormat::Float32x3
                            | VertexFormat::Float32x4 => raw
                                .chunks_exact(4)
                                .map(|c| {
                                    f32::from_le_bytes([c[0], c[1], c[2], c[3]]).to_string()
                                })
                                .collect::<Vec<_>>()
                                .join(","),
                            VertexFormat::Unorm8x4 => raw
                                .iter()
                                .map(|b| format!("{:.4}", f32::from(*b) / 255.0))
                                .collect::<Vec<_>>()
                                .join(","),
                            VertexFormat::Snorm8x4 => raw
                                .iter()
                                .map(|b| (*b as i8).to_string())
                                .collect::<Vec<_>>()
                                .join(","),
                            VertexFormat::Uint32
                            | VertexFormat::Uint32x2
                            | VertexFormat::Uint32x3
                            | VertexFormat::Uint32x4 => raw
                                .chunks_exact(4)
                                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]).to_string())
                                .collect::<Vec<_>>()
                                .join(","),
                            VertexFormat::Uint8x4 => raw
                                .iter()
                                .map(|b| b.to_string())
                                .collect::<Vec<_>>()
                                .join(","),
                            VertexFormat::Sint8x4 => raw
                                .iter()
                                .map(|b| (*b as i8).to_string())
                                .collect::<Vec<_>>()
                                .join(","),
                        };
                        parts.push_str(&format!(
                            " vgpr{}@{at}({:?})=[{value}]",
                            attr.vgpr, attr.format
                        ));
                    }
                    decoded.push_str(&format!(" v{vi}:{parts};"));
                }
                let sampler_sources: Vec<String> = plan
                    .textures
                    .iter()
                    .map(|t| format!("{:?}", t.sampler_source))
                    .collect();
                let resolved_samplers: Vec<String> = samplers
                    .iter()
                    .map(|s| {
                        format!(
                            "slot{} filter={:#x} addr=[{},{},{}] bias={} lod=[{}..{}] aniso_log2={} border={:?}",
                            s.slot,
                            s.desc.filter,
                            s.desc.address_u,
                            s.desc.address_v,
                            s.desc.address_w,
                            s.desc.mip_lod_bias,
                            s.desc.min_lod,
                            s.desc.max_lod,
                            s.desc.max_aniso_ratio_log2,
                            s.desc.border_color
                        )
                    })
                    .collect();
                eprintln!(
                    "[PHOENIX-V44-DRAW-INPUT] seq={seq} vb={vh:?} backing={:?} data_len={} shadow_len={} bound_stride={} bound_offset={} abi_stride={stride} count={count} first={first} indexed={} strip={strip} topology={:?} expanded={draw_count} staged_bytes={} target={:?} viewport={:?} clear={:?} pending_clear={} first_vertex_raw={:02x?}",
                    vr.guest_backing_addr,
                    vr.data.len(),
                    vr.shadow_len,
                    st.vertex_stride,
                    st.vertex_offset,
                    indexed.is_some(),
                    plan.topology,
                    staged.len(),
                    st.target_handle,
                    st.viewport,
                    st.clear_color,
                    st.pending_clear,
                    staged.get(..stride).unwrap_or(&[])
                );
                eprintln!("[PHOENIX-V44-VB] seq={seq} decoded:{decoded}");
                eprintln!(
                    "[PHOENIX-V44-DRAW-STATE] seq={seq} plan_depth={} depth_state={:?} stencil={:?} depth_target={:?} depth_token={} prepared_depth_format={:?} attachments={:?} blend_factor={:?} quad_mask={:#x} depth_bounds={:?} stencil_ref={} textures={:?} sampler_sources={sampler_sources:?} samplers={resolved_samplers:?}",
                    plan.depth,
                    plan.depth_state,
                    plan.stencil,
                    st.depth_target,
                    depth.is_some(),
                    prepared_desc.map(|d| d.depth_format),
                    prepared_desc.map(|d| &d.attachments),
                    st.blend_factor,
                    st.quad_mask,
                    st.depth_bounds,
                    st.stencil_reference,
                    textures
                        .iter()
                        .map(|t| {
                            format!(
                                "slot{} {:?} {}x{} bytes={} hash={:?}",
                                t.slot,
                                t.format,
                                t.width,
                                t.height,
                                t.bytes.len(),
                                t.content_hash
                            )
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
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
                retained_target: None,
            })
        };
        let render = |initial: Option<&[u8]>| {
            let mut outputs = invoke(initial, &[]).map_err(|e| {
                Self::phoenix_v44_postconst_fail_trace(
                    "renderer_invoke",
                    format!(
                        "err={e:?} vertices={draw_count} textures={} samplers={} color={} depth={} viewport={:?}",
                        textures.len(),
                        samplers.len(),
                        plan.color,
                        plan.depth,
                        st.viewport
                    ),
                );
                e
            })?;
            if outputs.len() != 1 {
                Self::phoenix_v44_postconst_fail_trace(
                    "renderer_outputs_len",
                    format!("outputs={} color={}", outputs.len(), plan.color),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            Self::phoenix_v44_pixels_trace(&outputs[0], plan.color, draw_count);
            Ok(outputs.remove(0))
        };
        if !plan.additional_formats.is_empty() || st.additional[0].is_some() {
            let viewport = st.viewport;
            let clear = st.clear_color;
            let stencil_reference = st.stencil_reference;
            // SAFETY: see phoenix_v44_draw_explicit_impl doc; all reads
            // through `memory` above completed before this commit.
            let memory_mut_ref = (!memory_mut.is_null()).then(|| unsafe { &mut *memory_mut });
            let result = self.render_color_set_with_guest_memory(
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
                        retained_target: None,
                    })
                    .map_err(|e| {
                        Self::phoenix_v44_postconst_fail_trace(
                            "additional_renderer_invoke",
                            format!(
                                "err={e:?} seeds={} color={} depth={}",
                                seeds.len(),
                                plan.color,
                                plan.depth
                            ),
                        );
                        e
                    })
                },
            );
            if let Err(e) = &result {
                Self::phoenix_v44_postconst_fail_trace(
                    "additional_color_set",
                    format!(
                        "err={e:?} additional_formats={:?} additional0={:?} target={target:?} viewport={viewport:?}",
                        plan.additional_formats, st.additional[0]
                    ),
                );
            }
            return result;
        } else if plan.color == 87 {
            let r = self.phoenix_v370_color_entry(target, 87).map_err(|e| {
                Self::phoenix_v44_postconst_fail_trace(
                    "color87_entry",
                    format!(
                        "err={e:?} target={target:?} viewport={w}x{h} total={total}",
                    ),
                );
                e
            })?;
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
                let r = self.resources.get(&target).ok_or_else(|| {
                    Self::phoenix_v44_postconst_fail_trace(
                        "target_missing_raw",
                        format!(
                            "target={target:?} viewport={w}x{h} color={} total={total} retained={}",
                            plan.color,
                            self.phoenix_v16_msaa.contains_key(&target),
                        ),
                    );
                    GraphicsError::InvalidResourceHandle
                })?;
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
            let r = self.resources.get_mut(&target).ok_or_else(|| {
                Self::phoenix_v44_postconst_fail_trace(
                    "target_missing_raw_write",
                    format!(
                        "target={target:?} viewport={w}x{h} color={} total={total} retained={}",
                        plan.color,
                        self.phoenix_v16_msaa.contains_key(&target),
                    ),
                );
                GraphicsError::InvalidResourceHandle
            })?;
            r.data.copy_from_slice(&pixels);
            st.rendered_output = None;
            st.pending_clear = false;
            st.phoenix_v18_attachment_work = true;
        } else if let Some(r) = self.resources.get(&target) {
            if !Self::phoenix_v44_color28_target_ok(
                r,
                device,
                (w, h),
                total,
                self.swizzle_modes.contains_key(&target),
            ) {
                Self::phoenix_v44_postconst_fail_trace(
                    "target_guard_color28",
                    format!(
                        "target={target:?} device_ok={} dxgi={} texture_format={:?} state={:#x} dimension={:?} array={} mips={} dims={}x{} viewport={w}x{h} data_len={} shadow_len={} total={total} guest_backing={:?} swizzle={}",
                        r.device == device,
                        r.dxgi_format,
                        r.texture_format,
                        r.state.0,
                        r.desc.dimension,
                        r.desc.depth_or_array_size,
                        r.desc.mip_levels,
                        r.desc.width,
                        r.desc.height,
                        r.data.len(),
                        r.shadow_len,
                        r.guest_backing_addr,
                        self.swizzle_modes.contains_key(&target),
                    ),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Seed from the host shadow, mirroring the V36 pulling
            // predecessor: a bind-dropped shadow (empty `data`, full
            // `shadow_len`, guest-backed) reads as zeros rather than
            // passing a short initial slice to the renderer. The
            // guard above pinned desc dims == viewport, so the shadow
            // row pitch equals the viewport pitch and a contiguous
            // copy of the available prefix is exact. When the shadow
            // already holds the whole frame prefix (`data.len() >=
            // total`, the guard's capacity term), the seed borrows
            // that prefix directly: byte-identical to the former
            // zero-filled buffer plus prefix copy of `min(len, total)`
            // bytes, without the memset and shadow copy. A partial
            // shadow keeps the zero-filled prefix copy exactly as
            // before, and a pending clear still seeds `None`.
            let seed = if st.pending_clear {
                None
            } else if r.data.len() >= total {
                Some(std::borrow::Cow::Borrowed(&r.data[..total]))
            } else {
                let mut buf = vec![0u8; total];
                let n = r.data.len().min(total);
                buf[..n].copy_from_slice(&r.data[..n]);
                Some(std::borrow::Cow::Owned(buf))
            };
            let pixels = render(seed.as_deref())?;
            if pixels.len() != total {
                Self::phoenix_v44_postconst_fail_trace(
                    "pixels_len_color28",
                    format!(
                        "pixels={} total={total} target={target:?} viewport={w}x{h}",
                        pixels.len()
                    ),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Full-coverage commit (`commit_draw_full`): the former
            // all-true `vec![true; w * h]` mask is exactly the
            // no-mask variant's conceptually all-true coverage, so
            // extent validation and the scissor filter are unchanged
            // without the per-draw mask allocation.
            Self::phoenix_v36_commit_draw_full(
                &mut self.resources,
                st.viewport,
                st.scissor,
                st.clear_color,
                st.target_handle,
                &mut st.rendered_output,
                &mut st.pending_clear,
                pixels,
            )?;
        } else {
            // Retained-token target: placed resources created through
            // `create_phoenix_v16_msaa` live only in `phoenix_v16_msaa`,
            // never in `resources`, so the lookup above misses by
            // construction (wr108: target 27800, whose scoped-UAV
            // barrier refusals at recording time show the same miss
            // while the predecessor V36 retained path drew into its
            // token in the same list). Seed from the token, render,
            // and write the exact bytes back through the token write
            // callback (byte-exact for RGBA8 tokens; the callback name
            // is the fmt87 wiring's, the Metal write itself copies
            // bytes verbatim). A target in neither table keeps the
            // former `InvalidResourceHandle`, now traced instead of
            // silent.
            let Some(e) = self.phoenix_v16_msaa.get(&target) else {
                Self::phoenix_v44_postconst_fail_trace(
                    "target_missing_color28",
                    format!(
                        "target={target:?} in_resources=false in_msaa=false viewport={w}x{h} total={total} color={}",
                        plan.color
                    ),
                );
                return Err(GraphicsError::InvalidResourceHandle);
            };
            let span_ok = memory.cxxviii_is_physical_span(e.desc.base, e.desc.bytes)
                || memory
                    .clxxvii_sparse_backing(e.desc.base, e.desc.bytes)
                    .is_some();
            let aliased = self.phoenix_v16_msaa.iter().any(|(key, x)| {
                *key != target && x.device == device && x.desc.base == e.desc.base
            });
            if aliased
                || !Self::phoenix_v44_color28_msaa_target_ok(
                    e,
                    device,
                    (w, h),
                    total,
                    self.swizzle_modes.contains_key(&target),
                    span_ok,
                )
            {
                Self::phoenix_v44_postconst_fail_trace(
                    "target_guard_color28_msaa",
                    format!(
                        "target={target:?} device_ok={} fmt={} depth={} samples={} mips={} dims={}x{} viewport={w}x{h} bytes={} total={total} span_ok={span_ok} aliased={aliased} swizzle={} state={:#x}",
                        e.device == device,
                        u32::from_le_bytes(e.desc.clear[..4].try_into().unwrap()),
                        e.desc.depth,
                        e.desc.samples,
                        e.desc.mip_levels,
                        e.desc.width,
                        e.desc.height,
                        e.desc.bytes,
                        self.swizzle_modes.contains_key(&target),
                        e.state.0,
                    ),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            let token = e.token.clone();
            let initial;
            let seed = if st.pending_clear {
                None
            } else {
                let read = self.phoenix_v369_alpha_read.as_ref().ok_or_else(|| {
                    Self::phoenix_v44_postconst_fail_trace(
                        "color28_msaa_read_unavailable",
                        format!("target={target:?} viewport={w}x{h} total={total}"),
                    );
                    GraphicsError::NativeMetalRequired
                })?;
                let bytes = read(&token).map_err(|err| {
                    Self::phoenix_v44_postconst_fail_trace(
                        "color28_msaa_read",
                        format!(
                            "err={err:?} target={target:?} viewport={w}x{h} total={total}"
                        ),
                    );
                    err
                })?;
                if bytes.len() != total {
                    Self::phoenix_v44_postconst_fail_trace(
                        "color28_msaa_read_len",
                        format!(
                            "read={} total={total} target={target:?} viewport={w}x{h}",
                            bytes.len()
                        ),
                    );
                    return Err(GraphicsError::InvalidDescriptor);
                }
                initial = bytes;
                Some(initial.as_slice())
            };
            let pixels = render(seed)?;
            if pixels.len() != total {
                Self::phoenix_v44_postconst_fail_trace(
                    "pixels_len_color28_msaa",
                    format!(
                        "pixels={} total={total} target={target:?} viewport={w}x{h}",
                        pixels.len()
                    ),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            let changed = seed.is_some_and(|s| s != pixels.as_slice());
            let write = self.phoenix_v370_bgra_write.as_ref().ok_or_else(|| {
                Self::phoenix_v44_postconst_fail_trace(
                    "color28_msaa_write_unavailable",
                    format!("target={target:?} viewport={w}x{h} total={total}"),
                );
                GraphicsError::NativeMetalRequired
            })?;
            write(&token, &pixels).map_err(|err| {
                Self::phoenix_v44_postconst_fail_trace(
                    "color28_msaa_write",
                    format!("err={err:?} target={target:?} viewport={w}x{h} total={total}"),
                );
                err
            })?;
            // Present-resolve stamp, mirroring the predecessor's
            // retained-token draw (pipelines.rs): later present
            // association keys on this sequence, not on the shadow
            // commit below (which has no resource to write).
            self.phoenix_v36_8_draw_seq = self.phoenix_v36_8_draw_seq.saturating_add(1);
            let draw_seq = self.phoenix_v36_8_draw_seq;
            if let Some(entry) = self.phoenix_v16_msaa.get_mut(&target) {
                entry.phoenix_v36_8_draw_seq = draw_seq;
            }
            self.phoenix_v36_8_present_source = Some((target, draw_seq));
            // Full-coverage commit, as at the ordinary-resource
            // branch above: no-mask is the all-true coverage this
            // call formerly allocated per draw.
            Self::phoenix_v36_commit_draw_full(
                &mut self.resources,
                st.viewport,
                st.scissor,
                st.clear_color,
                st.target_handle,
                &mut st.rendered_output,
                &mut st.pending_clear,
                pixels,
            )
            .map_err(|err| {
                Self::phoenix_v44_postconst_fail_trace(
                    "commit_color28_msaa",
                    format!("err={err:?} target={target:?} viewport={w}x{h} total={total}"),
                );
                err
            })?;
            static COLOR28_RETAINED_SEQ: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let rseq = COLOR28_RETAINED_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if rseq <= 8 || rseq % 120 == 0 {
                eprintln!(
                    "[PHOENIX-V44-COLOR28-RETAINED] seq={rseq} target={target:?} vertices={count} viewport={w}x{h} pending_clear={} changed={changed}",
                    seed.is_none()
                );
            }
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

#[cfg(test)]
mod strip_expansion_tests {
    use super::*;

    /// Hand-derived indexed expansion: raw ids `[a, b, c, d]` are the
    /// strip triangles `(a, b, c)` and `(c, b, d)`; a six-id strip
    /// adds `(c, d, e)` and `(e, d, f)`.
    #[test]
    fn indexed_strip_ids_expand_with_alternate_winding() {
        assert_eq!(
            GraphicsContext::expand_strip_vertex_ids(&[10, 20, 30, 40]),
            vec![10, 20, 30, 30, 20, 40]
        );
        assert_eq!(
            GraphicsContext::expand_strip_vertex_ids(&[10, 20, 30, 40, 50, 60]),
            vec![10, 20, 30, 30, 20, 40, 30, 40, 50, 50, 40, 60]
        );
    }

    /// Non-indexed staging feeds the same expansion the consecutive
    /// id range `first..first+count` (here first=5, count=4).
    #[test]
    fn non_indexed_strip_range_ids_expand_in_place() {
        let raw: Vec<usize> = (5..9).collect();
        assert_eq!(
            GraphicsContext::expand_strip_vertex_ids(&raw),
            vec![5, 6, 7, 7, 6, 8]
        );
    }

    /// A repeated id (a degenerate strip seam) stays repeated, so
    /// the seam triangle remains degenerate in the list; the next
    /// triangle keeps the strip's following connectivity.
    #[test]
    fn degenerate_repeated_vertex_is_preserved() {
        assert_eq!(
            GraphicsContext::expand_strip_vertex_ids(&[7, 7, 9, 11]),
            vec![7, 7, 9, 9, 7, 11]
        );
    }

    /// Fewer than three ids form no triangle (the submit_sync V44
    /// branches no-op such draws before staging); exactly three ids
    /// are the single list triangle unchanged.
    #[test]
    fn fewer_than_three_ids_expand_to_none() {
        assert!(GraphicsContext::expand_strip_vertex_ids(&[]).is_empty());
        assert!(GraphicsContext::expand_strip_vertex_ids(&[1]).is_empty());
        assert!(GraphicsContext::expand_strip_vertex_ids(&[1, 2]).is_empty());
        assert_eq!(
            GraphicsContext::expand_strip_vertex_ids(&[4, 5, 6]),
            vec![4, 5, 6]
        );
    }
}

#[cfg(test)]
mod color28_target_guard_tests {
    use super::*;

    const DEVICE: GraphicsHandle = GraphicsHandle {
        id: 2,
        generation: 1,
    };

    /// Hand-built color28 target mirroring the wr106 fault print
    /// (resource 1036: 3840x2160, state 0x4, guest-backed at
    /// 0x304610000, full-length shadow), parametrized for the
    /// reject cases.
    fn color28_resource(
        width: u64,
        height: u32,
        data_len: usize,
        shadow_len: u64,
        dxgi_format: u32,
        texture_format: Option<TextureFormat>,
        guest_backing_addr: Option<u64>,
    ) -> GraphicsResource {
        GraphicsResource {
            handle: GraphicsHandle {
                id: 1036,
                generation: 1,
            },
            device: DEVICE,
            desc: ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width,
                height,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: true,
            },
            state: ResourceStates::RENDER_TARGET,
            guest_backing_addr,
            guest_borrowed: false,
            data: vec![0; data_len],
            shadow_len,
            texture_format,
            rendered_epoch: 0,
            guest_write_epoch: 0,
            phoenix_v36_4_clear_epoch: 1,
            presented_epoch: 0,
            presented_guest_epoch: 0,
            draw_count_since_present: 0,
            explicit_clear_since_present: false,
            last_submitted_ns: 0,
            last_gpu_completed_ns: 0,
            dxgi_format,
        }
    }

    fn ok(r: &GraphicsResource, viewport: (usize, usize), total: usize, swizzled: bool) -> bool {
        GraphicsContext::phoenix_v44_color28_target_ok(r, DEVICE, viewport, total, swizzled)
    }

    /// The wr106 fault: every sub-condition passed except the former
    /// guest-backing term. The guest-backed 3840x2160 target must now
    /// be admitted, as the predecessor V36 path admitted it.
    #[test]
    fn wr106_guest_backed_3840x2160_target_is_admitted() {
        let total = 3840 * 2160 * 4;
        let r = color28_resource(
            3840,
            2160,
            total,
            total as u64,
            28,
            Some(TextureFormat::Rgba8Unorm),
            Some(0x304610000),
        );
        assert!(ok(&r, (3840, 2160), total, false));
    }

    #[test]
    fn genuinely_bad_targets_still_refuse() {
        // Dims mismatch against the viewport.
        let r = color28_resource(
            1920,
            2160,
            32,
            32,
            28,
            Some(TextureFormat::Rgba8Unorm),
            None,
        );
        assert!(!ok(&r, (3840, 2160), 3840 * 2160 * 4, false));
        // Data short without backing: logical shadow genuinely short.
        let total = 4 * 2 * 4;
        let r = color28_resource(
            4,
            2,
            0,
            0,
            28,
            Some(TextureFormat::Rgba8Unorm),
            None,
        );
        assert!(!ok(&r, (4, 2), total, false));
        // Wrong DXGI format.
        let r = color28_resource(
            4,
            2,
            total,
            total as u64,
            87,
            Some(TextureFormat::Rgba8Unorm),
            None,
        );
        assert!(!ok(&r, (4, 2), total, false));
    }

    #[test]
    fn dropped_shadow_and_unbacked_targets_keep_predecessor_semantics() {
        let total = 4 * 2 * 4;
        // Bind-dropped guest-backed shadow (empty data, full
        // shadow_len): admitted with a zero seed, as the
        // predecessor admitted it.
        let r = color28_resource(
            4,
            2,
            0,
            total as u64,
            28,
            Some(TextureFormat::Rgba8Unorm),
            Some(0x10000),
        );
        assert!(ok(&r, (4, 2), total, false));
        // Ordinary unbacked full shadow stays admitted.
        let r = color28_resource(
            4,
            2,
            total,
            total as u64,
            28,
            Some(TextureFormat::Rgba8Unorm),
            None,
        );
        assert!(ok(&r, (4, 2), total, false));
        // Swizzled target still refuses.
        assert!(!ok(&r, (4, 2), total, true));
    }
}

#[cfg(test)]
mod color28_msaa_target_tests {
    use super::*;

    const DEVICE: GraphicsHandle = GraphicsHandle {
        id: 2,
        generation: 1,
    };

    fn msaa_entry(
        fmt: u32,
        samples: usize,
        width: usize,
        height: usize,
        bytes: u64,
    ) -> PhoenixV16MsaaEntry {
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&fmt.to_le_bytes());
        PhoenixV16MsaaEntry {
            device: DEVICE,
            desc: PhoenixV16MsaaDesc {
                base: 0x10000,
                bytes,
                width,
                height,
                samples,
                mip_levels: 1,
                depth: false,
                clear,
            },
            token: Arc::new(1u32),
            state: ResourceStates::RENDER_TARGET,
            phoenix_v368_clear_mask: 0,
            phoenix_v36_8_draw_seq: 0,
        }
    }

    fn ok(
        e: &PhoenixV16MsaaEntry,
        viewport: (usize, usize),
        total: usize,
        swizzled: bool,
        span_ok: bool,
    ) -> bool {
        GraphicsContext::phoenix_v44_color28_msaa_target_ok(
            e,
            DEVICE,
            viewport,
            total,
            swizzled,
            span_ok,
        )
    }

    /// The wr108 retained shape: a 3840x2160 format-28 token with full
    /// capacity and a live span is admitted; every broken term refuses.
    #[test]
    fn wr108_retained_3840x2160_token_is_admitted_and_bad_terms_refuse() {
        let total = 3840 * 2160 * 4;
        let e = msaa_entry(28, 1, 3840, 2160, total as u64);
        assert!(ok(&e, (3840, 2160), total, false, true));
        // No live placed span.
        assert!(!ok(&e, (3840, 2160), total, false, false));
        // Swizzled.
        assert!(!ok(&e, (3840, 2160), total, true, true));
        // Wrong format word.
        let e = msaa_entry(87, 1, 3840, 2160, total as u64);
        assert!(!ok(&e, (3840, 2160), total, false, true));
        // Multisample token is not the single-sample presentable shape.
        let e = msaa_entry(28, 4, 3840, 2160, total as u64);
        assert!(!ok(&e, (3840, 2160), total, false, true));
        // Short capacity.
        let e = msaa_entry(28, 1, 3840, 2160, (total - 4) as u64);
        assert!(!ok(&e, (3840, 2160), total, false, true));
        // Extent mismatch against the viewport.
        let e = msaa_entry(28, 1, 1920, 2160, total as u64);
        assert!(!ok(&e, (3840, 2160), total, false, true));
        // The token read/write callbacks refuse >4096 per dimension.
        let e = msaa_entry(28, 1, 8192, 2, (8192 * 2 * 4) as u64);
        assert!(!ok(&e, (8192, 2), 8192 * 2 * 4, false, true));
    }

    struct DrawHarness {
        g: GraphicsContext,
        entry: Rdna2PipelineEntry,
        st: PhoenixV36ExecState,
        memory: GuestMemory,
        device: GraphicsHandle,
        written: Arc<std::sync::Mutex<Vec<u8>>>,
        seen_initial: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    }

    /// A 2x2 color28 V44 draw whose target is either a retained token
    /// (wr108 shape: absent from `resources`, present in
    /// `phoenix_v16_msaa`) or a handle in neither table. The token's
    /// placement span is a real scatter-mapped physical span, as in
    /// the memory scatter tests, so the span term passes for the
    /// same reason it passes on the live path.
    fn harness(target_is_msaa: bool) -> DrawHarness {
        const PAGE: u64 = 65536;
        const ADDRESSES: u64 = 0x100000;
        const TOKENS: u64 = 0x110000;
        const COUNT: u64 = 0x11f000;
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        memory
            .map_region(
                ADDRESSES,
                0x20000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_u64(COUNT, 1).unwrap();
        assert_eq!(memory.cxiv_allocate_pages(0x280, COUNT, TOKENS), Ok(1));
        let span_base = memory.wave48_reserve_gpu_va(0, 2 * PAGE).unwrap() + PAGE;
        memory.write_u64(ADDRESSES, span_base).unwrap();
        assert_eq!(memory.phoenix_scatter_map(ADDRESSES, 1, TOKENS), Ok(()));
        assert!(memory.cxxviii_is_physical_span(span_base, 16));

        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let root = g
            .create_com_root_signature_model(
                device,
                Rts0RootSignature {
                    version: 2,
                    flags: 0,
                    static_samplers: vec![],
                    parameters: vec![],
                },
            )
            .unwrap();
        let vb = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 48,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        for (i, b) in g.resources.get_mut(&vb).unwrap().data.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        let target = if target_is_msaa {
            g.set_phoenix_v16_msaa_factory(|_, _| Ok(Arc::new(1u32)));
            let mut clear = [0u8; 20];
            clear[..4].copy_from_slice(&28u32.to_le_bytes());
            let target = g
                .create_phoenix_v16_msaa(
                    device,
                    PhoenixV16MsaaDesc {
                        base: span_base,
                        bytes: 16,
                        width: 2,
                        height: 2,
                        samples: 1,
                        mip_levels: 1,
                        depth: false,
                        clear,
                    },
                )
                .unwrap();
            // The wr108 precondition: the token lives outside
            // `resources`, so the ordinary lookup misses it.
            assert!(!g.resources.contains_key(&target));
            target
        } else {
            GraphicsHandle {
                id: 9999,
                generation: 1,
            }
        };
        let seen_initial = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&seen_initial);
        g.set_phoenix_v44_attachment_backend(
            |_, _, _, _, _, _| Err(GraphicsError::Unsupported("unused in test")),
            move |draw| {
                *seen.lock().unwrap() = draw.initial.map(|b| b.to_vec());
                Ok(vec![vec![3u8; draw.viewport.0 * draw.viewport.1 * 4]])
            },
        );
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let written2 = Arc::clone(&written);
        g.set_phoenix_v369_alpha_read(|_| Ok(vec![9u8; 16]));
        g.set_phoenix_v370_bgra_write(move |_, bytes| {
            *written2.lock().unwrap() = bytes.to_vec();
            Ok(())
        });
        let entry = Rdna2PipelineEntry {
            device,
            compiled: None,
            abi: Some(GraphicsAbi::synthetic()),
            phoenix_v27_roots: None,
            phoenix_v36_graphics: None,
            phoenix_v44: Some(PhoenixV44Plan {
                topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
                root,
                bindings: vec![],
                textures: vec![],
                color: 28,
                additional_formats: vec![],
                depth: 0,
                depth_state: [8, 0],
                stencil: [0; 7],
            }),
        };
        let mut st = PhoenixV36ExecState::new();
        st.vertex_resource = Some(vb);
        st.vertex_stride = 16;
        st.target_handle = Some(target);
        st.viewport = (2, 2);
        st.pending_clear = false;
        st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
        DrawHarness {
            g,
            entry,
            st,
            memory,
            device,
            written,
            seen_initial,
        }
    }

    #[test]
    fn packed_list_shadow_stages_exact_offset_and_first_vertex() {
        let mut h = harness(true);
        let vb = h.st.vertex_resource.unwrap();
        let r = h.g.resources.get_mut(&vb).unwrap();
        r.desc.width = 68;
        r.shadow_len = 68;
        r.data = (0..68).collect();
        h.st.vertex_offset = 4;
        h.g.set_phoenix_v44_attachment_backend(
            |_, _, _, _, _, _| Err(GraphicsError::Unsupported("unused in test")),
            |draw| {
                assert_eq!(draw.vertex_buffers[0].bytes, (20..68).collect::<Vec<u8>>());
                Ok(vec![vec![3; 16]])
            },
        );
        h.g.phoenix_v44_draw_explicit(&mut h.st, &h.entry, &mut h.memory, h.device, 3, 1, None)
            .unwrap();
    }

    #[test]
    fn packed_list_shadow_rejects_missing_last_byte_before_render() {
        let mut h = harness(true);
        let vb = h.st.vertex_resource.unwrap();
        let r = h.g.resources.get_mut(&vb).unwrap();
        r.shadow_len = 48;
        r.data.truncate(47);
        assert!(matches!(
            h.g.phoenix_v44_draw_explicit(&mut h.st, &h.entry, &mut h.memory, h.device, 3, 0, None),
            Err(GraphicsError::IndexOutOfRange)
        ));
        assert!(h.seen_initial.lock().unwrap().is_none());
    }

    #[test]
    fn retained_token_color28_draw_completes_and_writes_token() {
        let mut h = harness(true);
        h.g.phoenix_v44_draw_explicit(
            &mut h.st,
            &h.entry,
            &mut h.memory,
            h.device,
            3,
            0,
            None,
        )
        .unwrap();
        // Seed came from the token read callback, pixels went back
        // through the token write callback, and the draw counted.
        assert_eq!(*h.seen_initial.lock().unwrap(), Some(vec![9u8; 16]));
        assert_eq!(*h.written.lock().unwrap(), vec![3u8; 16]);
        assert_eq!(h.st.draw_count, 1);
        assert_eq!(h.st.rendered_output, Some(((2, 2), vec![3u8; 16])));
        let target = h.st.target_handle.unwrap();
        assert_eq!(h.g.phoenix_v36_8_present_source, Some((target, 1)));
        assert_eq!(h.g.phoenix_v16_msaa[&target].phoenix_v36_8_draw_seq, 1);
    }

    /// Seed equivalence for the ordinary-resource color28 branch,
    /// with an echo renderer (the backend returns its `initial`
    /// seed verbatim, or 77s when there is no seed): a full-length
    /// shadow seeds directly from `data`, a partial shadow seeds
    /// the former zero-filled prefix copy, and a bind-dropped
    /// shadow seeds zeros. In every case the committed frame and
    /// the written-back shadow are the hand-derived seed bytes.
    fn ordinary_seed_case(
        data: Vec<u8>,
        shadow_len: u64,
        guest_backing_addr: Option<u64>,
    ) -> (Option<Vec<u8>>, Vec<u8>, Vec<u8>) {
        let mut h = harness(false);
        let handle = h.st.target_handle.unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let seen2 = Arc::clone(&seen);
        h.g.set_phoenix_v44_attachment_backend(
            |_, _, _, _, _, _| Err(GraphicsError::Unsupported("unused in test")),
            move |draw| {
                let initial = draw.initial.map(|b| b.to_vec());
                *seen2.lock().unwrap() = initial.clone();
                Ok(vec![initial.unwrap_or_else(|| {
                    vec![77u8; draw.viewport.0 * draw.viewport.1 * 4]
                })])
            },
        );
        h.g.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device: h.device,
                desc: ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                state: ResourceStates::RENDER_TARGET,
                guest_backing_addr,
                guest_borrowed: false,
                data,
                shadow_len,
                texture_format: Some(TextureFormat::Rgba8Unorm),
                rendered_epoch: 0,
                guest_write_epoch: 0,
                phoenix_v36_4_clear_epoch: 1,
                presented_epoch: 0,
                presented_guest_epoch: 0,
                draw_count_since_present: 0,
                explicit_clear_since_present: false,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format: 28,
            },
        );
        h.g.phoenix_v44_draw_explicit(&mut h.st, &h.entry, &mut h.memory, h.device, 3, 0, None)
            .unwrap();
        let rendered = h.st.rendered_output.clone().unwrap().1;
        let shadow = h.g.resources[&handle].data.clone();
        (seen.lock().unwrap().clone(), rendered, shadow)
    }

    #[test]
    fn ordinary_color28_seed_paths_produce_hand_derived_frames() {
        // 2x2 RGBA8 frame, texel bytes 1..=16 in row-major order.
        let full: Vec<u8> = (1..=16u8).collect();
        let (seen, rendered, shadow) = ordinary_seed_case(full.clone(), 16, None);
        assert_eq!(seen, Some(full.clone()));
        assert_eq!(rendered, full);
        assert_eq!(shadow, full);

        // Partial shadow (first two texels present, `shadow_len`
        // full): the zero-filled prefix copy is unchanged.
        let mut partial_expected: Vec<u8> = (1..=8u8).collect();
        partial_expected.resize(16, 0);
        let (seen, rendered, shadow) =
            ordinary_seed_case((1..=8u8).collect(), 16, None);
        assert_eq!(seen, Some(partial_expected.clone()));
        assert_eq!(rendered, partial_expected);
        assert_eq!(shadow, partial_expected);

        // Bind-dropped shadow (empty `data`, full `shadow_len`,
        // guest-backed): zero seed, exactly as before.
        let zeros = vec![0u8; 16];
        let (seen, rendered, shadow) = ordinary_seed_case(Vec::new(), 16, Some(0x10000));
        assert_eq!(seen, Some(zeros.clone()));
        assert_eq!(rendered, zeros);
        assert_eq!(shadow, zeros);
    }

    #[test]
    fn target_in_neither_table_still_refuses_invalid_resource_handle() {
        let mut h = harness(false);
        let result = h.g.phoenix_v44_draw_explicit(
            &mut h.st,
            &h.entry,
            &mut h.memory,
            h.device,
            3,
            0,
            None,
        );
        assert!(matches!(
            result,
            Err(GraphicsError::InvalidResourceHandle)
        ));
        assert_eq!(h.st.draw_count, 0);
    }
}

#[cfg(test)]
mod cbv_snapshot_source_tests {
    use super::*;

    fn buffer_desc(bytes: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width: bytes,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        }
    }

    /// Hand-derived 96-byte CBV image mirroring the wr109 shape (a
    /// 96-byte view whose pixel shader reads a colour at +0x20): the
    /// first 32 bytes are 0x11, the tint at +0x20 is four 1.0f32
    /// (0x3f800000 LE), the tail is 0x22.
    fn hand_cbv() -> [u8; 96] {
        let mut cbv = [0x22u8; 96];
        cbv[..32].fill(0x11);
        for word in cbv[32..48].chunks_exact_mut(4) {
            word.copy_from_slice(&1.0f32.to_le_bytes());
        }
        cbv
    }

    #[test]
    fn guest_backed_dropped_shadow_snapshot_live_reads_guest_bytes() {
        const BASE: u64 = 0x10000;
        const SIZE: u64 = 4096;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                BASE,
                SIZE as usize,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        let cbv = hand_cbv();
        memory.write_bytes(BASE + 64, &cbv).unwrap();

        // Placed-buffer shape (wr109 resource 600): committed with a
        // bound guest address and a full-length zero shadow.
        let h = g
            .create_committed_resource(
                device,
                buffer_desc(SIZE),
                ResourceStates::COMMON,
                Some(BASE),
            )
            .unwrap();
        // Bind-dropped shadow class: bytes cleared, logical length
        // retained. A shadow-reading snapshot would return zeros (or
        // error); the snapshot must live-read the guest bytes.
        g.resources.get_mut(&h).unwrap().data.clear();
        assert!(g.resources[&h].data.is_empty());
        assert_eq!(g.resources[&h].shadow_len, SIZE);
        assert_eq!(g.effective_guest_backing_addr(h), Some(BASE));

        let snapshot = g
            .phoenix_v44_buffer(
                &memory,
                device,
                h,
                64,
                96,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
            )
            .unwrap();
        assert_eq!(snapshot, cbv);
        assert_eq!(&snapshot[32..48], &1.0f32.to_le_bytes().repeat(4));
    }

    #[test]
    fn unbacked_snapshot_reads_shadow_bytes() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let memory = GuestMemory::new();
        let h = g
            .create_committed_resource(device, buffer_desc(4096), ResourceStates::COMMON, None)
            .unwrap();
        let cbv = hand_cbv();
        g.resources.get_mut(&h).unwrap().data[64..160].copy_from_slice(&cbv);
        assert_eq!(g.effective_guest_backing_addr(h), None);

        let snapshot = g
            .phoenix_v44_buffer(
                &memory,
                device,
                h,
                64,
                96,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER.0,
            )
            .unwrap();
        assert_eq!(snapshot, cbv);
    }

    /// Hand-built dynamic-CBV draw state mirroring
    /// `phoenix_v66_dynamic_descriptor_resolves_live_slot`: slot 3 is a
    /// 131072-byte CBV view at offset 256 (over the old 64 KiB reject),
    /// slot 4 is a 32-byte view at the same offset. Root constant 2
    /// selects slot 3, root constant 3 selects slot 4.
    fn dynamic_cbv_setup(
        required_bytes: u32,
    ) -> (
        GraphicsContext,
        GraphicsHandle,
        PhoenixV36ExecState,
        PhoenixV44Plan,
        GuestMemory,
        GraphicsHandle,
    ) {
        PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let root = phoenix_v66_test_layout(&mut g, device);
        let heap = g.create_descriptor_heap(device, 0, 16, true).unwrap();
        let buffer = g
            .create_committed_resource(
                device,
                buffer_desc(256 + 131072),
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        for (i, b) in g
            .resources
            .get_mut(&buffer)
            .unwrap()
            .data
            .iter_mut()
            .enumerate()
        {
            *b = (i % 253) as u8 + 1;
        }
        // Hand-built slots: `create_constant_buffer_view` caps view
        // size at 65536, so an oversize descriptor is written directly
        // to exercise the resolve-time dynamic arm.
        g.descriptor_heaps
            .get_mut(&heap.id)
            .unwrap()
            .slots
            .set(
                3,
                Some(Descriptor::Cbv {
                    resource: buffer,
                    offset: 256,
                    size: 131072,
                }),
            )
            .unwrap();
        g.descriptor_heaps
            .get_mut(&heap.id)
            .unwrap()
            .slots
            .set(
                4,
                Some(Descriptor::Cbv {
                    resource: buffer,
                    offset: 256,
                    size: 32,
                }),
            )
            .unwrap();
        let mut st = PhoenixV36ExecState::new();
        st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
        st.bindings.srv_heap = Some(heap.id);
        st.bindings.tables[1] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        st.bindings.table_revisions[1] = Some(g.descriptor_heaps[&heap.id].revision);
        st.bindings.root_constants.insert(0, vec![2, 0, 0, 0]);
        st.bindings
            .phoenix_v44_written
            .entry(0)
            .or_default()
            .insert(0);
        let code: Vec<u8> = PHOENIX_V66_TEST_PROGRAM
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let t = xenora_shader::phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        let index = t[0]
            .index
            .bind_entries(|r| (r == 2).then_some((1, 0)))
            .unwrap();
        let plan = PhoenixV44Plan {
            topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
            root,
            bindings: vec![
                PhoenixV44Binding {
                    metal: 1,
                    bytes: 4,
                    visibility: 5,
                    source: PhoenixV44Source::Constants {
                        parameter: 0,
                        register: 0,
                        space: 0,
                        first: 0,
                    },
                },
                PhoenixV44Binding {
                    metal: 2,
                    bytes: 65536,
                    visibility: 5,
                    source: PhoenixV44Source::NativeTableCbvDynamic {
                        parameter: 1,
                        offset: 0x20,
                        index,
                        required_bytes,
                    },
                },
            ],
            textures: Vec::new(),
            color: 28,
            additional_formats: Vec::new(),
            depth: 0,
            depth_state: [8, 0],
            stencil: [0; 7],
        };
        (g, device, st, plan, GuestMemory::new(), buffer)
    }

    #[test]
    fn dynamic_cbv_oversize_view_resolves_and_snapshots() {
        let (g, device, st, plan, memory, buffer) = dynamic_cbv_setup(48);
        let streams = g
            .phoenix_v44_constants(&st, &plan, device, &memory)
            .unwrap();
        let window = &streams[1].bytes;
        assert_eq!(window.len(), 65536);
        assert_eq!(&window[..48], &g.resources[&buffer].data[256..304]);
        assert_eq!(&window[..], &g.resources[&buffer].data[256..256 + 65536]);
        // A required extent beyond the legacy window sizes the window
        // to that extent instead of rejecting the draw.
        let mut wide = plan.clone();
        if let PhoenixV44Source::NativeTableCbvDynamic {
            ref mut required_bytes,
            ..
        } = wide.bindings[1].source
        {
            *required_bytes = 70000;
        }
        let streams = g
            .phoenix_v44_constants(&st, &wide, device, &memory)
            .unwrap();
        let window = &streams[1].bytes;
        assert_eq!(window.len(), 70000);
        assert_eq!(&window[..], &g.resources[&buffer].data[256..256 + 70000]);
        PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    }

    #[test]
    fn dynamic_cbv_undersize_view_still_rejects() {
        let (g, device, mut st, plan, memory, _buffer) = dynamic_cbv_setup(48);
        // Root constant 3 selects slot 4, whose 32-byte view is below
        // the 48 required bytes: refuse, never substitute a neighbour.
        st.bindings.root_constants.insert(0, vec![3, 0, 0, 0]);
        assert!(
            g.phoenix_v44_constants(&st, &plan, device, &memory)
                .is_err()
        );
        PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    }
}
