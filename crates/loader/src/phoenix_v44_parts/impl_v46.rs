impl GraphicsContext {
    fn phoenix_v46_live_table(
        &self,
        st: &PhoenixV36ExecState,
        device: GraphicsHandle,
        parameter: usize,
        offset: u32,
        sampler: bool,
    ) -> Result<Descriptor, GraphicsError> {
        let heap = if sampler {
            st.bindings.sampler_heap
        } else {
            st.bindings.srv_heap
        }
        .ok_or(GraphicsError::InvalidDescriptor)?;
        if self
            .descriptor_heaps
            .get(&heap)
            .is_none_or(|h| h.device != device)
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.resolve_binding(
            &st.bindings,
            RequiredBinding::Table {
                parameter,
                descriptor_offset: offset,
            },
            None,
        )
    }

    /// Loud, capped trace for a failed sampled-view resolution (wr104:
    /// CBV resolves, then "live sampled views: InvalidDescriptor" with no
    /// sampled trace in between). Prints the binding's source and sampler
    /// source, the best-effort heap/slot decoded from the bound table for
    /// the static sources (dynamic sources are re-evaluated from
    /// `constants` the same way the resolution code does), the host slot
    /// kind, and the 32 guest record bytes when that heap has a cpu_base.
    /// Fires only on failure paths; the `check` label names the exact
    /// guard that failed.
    fn phoenix_v46_sampled_fail_trace(
        &self,
        st: &PhoenixV36ExecState,
        b: Option<&PhoenixV44Texture>,
        memory: &GuestMemory,
        constants: &[AbiBufferStream],
        check: &str,
        err: &str,
    ) {
        static TRACE_COUNT: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        if TRACE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 64 {
            return;
        }
        let slot_info = |parameter: usize, logical: u32, what: &str| -> String {
            let Some(table) = st.bindings.tables.get(parameter).copied().flatten() else {
                return format!("{what}=<no table base param={parameter}>");
            };
            let Some((heap_handle, base_idx)) = self.decode_gpu_descriptor_handle(table.0)
            else {
                return format!("{what}=<undecodable table param={parameter}>");
            };
            let Some(slot) = base_idx.checked_add(logical) else {
                return format!("{what}=<slot overflow param={parameter} logical={logical}>");
            };
            let Some(heap) = self.descriptor_heaps.get(&heap_handle.id) else {
                return format!(
                    "{what}=heap={} slot={slot} host=<no such heap>",
                    heap_handle.id
                );
            };
            let host = match heap.slots.get(slot as usize) {
                Some(Descriptor::Cbv { size, .. }) => format!("Cbv(size={size})"),
                Some(Descriptor::Srv {
                    resource,
                    format,
                    level,
                }) => format!("Srv(resource={resource:?} format={format:?} level={level})"),
                Some(Descriptor::Sampler(d)) => format!(
                    "Sampler(filter=0x{:x} addr=[{},{},{}])",
                    d.filter, d.address_u, d.address_v, d.address_w
                ),
                Some(Descriptor::ConsoleSampler { .. }) => "ConsoleSampler".to_string(),
                Some(Descriptor::NullCbv) => "NullCbv".to_string(),
                Some(Descriptor::NullSrv { dimension, format }) => {
                    format!("NullSrv(dim={dimension:?} fmt={format})")
                }
                Some(other) => format!("{other:?}").chars().take(140).collect(),
                None => "EMPTY".to_string(),
            };
            let mut rec = [0u8; 32];
            let record = match heap.cpu_base {
                Some(base) if memory.read_bytes(base + u64::from(slot) * 32, &mut rec).is_ok() => {
                    format!("{rec:02x?}")
                }
                Some(_) => "unreadable".to_string(),
                None => "no-cpu-base".to_string(),
            };
            format!(
                "{what}=heap={} slot={slot} host={host} guest_record={record}",
                heap_handle.id
            )
        };
        let eval_index = |index: &xenora_shader::PhoenixV66Index| -> Option<u32> {
            index
                .eval(|slot, word| {
                    let stream = constants.iter().find(|s| s.slot == slot)?;
                    let at = usize::try_from(word).ok()?.checked_mul(4)?;
                    stream
                        .bytes
                        .get(at..at.checked_add(4)?)
                        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                })
                .ok()
        };
        let (bdesc, srv_info, sampler_info) = match b {
            Some(b) => {
                let srv_info = match &b.source {
                    PhoenixV44Source::NativeTableSrv { parameter, offset }
                    | PhoenixV44Source::TableSrv { parameter, offset, .. } => {
                        slot_info(*parameter, *offset, "srv")
                    }
                    PhoenixV44Source::NativeTableSrvDynamic {
                        parameter,
                        offset,
                        index,
                    } => match eval_index(index) {
                        Some(value) => match offset.checked_add(value) {
                            Some(byte) if byte % 32 == 0 => {
                                slot_info(*parameter, byte / 32, "srv_dynamic")
                            }
                            _ => format!("srv_dynamic=<byte offset unresolved param={parameter} index={value:#x}>"),
                        },
                        None => format!("srv_dynamic=<index eval failed param={parameter}>"),
                    },
                    other => format!("srv=<unhandled source {other:?}>"),
                };
                let sampler_info = match &b.sampler_source {
                    PhoenixV46SamplerSource::Table { parameter, offset, .. }
                    | PhoenixV46SamplerSource::NativeTable { parameter, offset } => {
                        slot_info(*parameter, *offset, "sampler")
                    }
                    PhoenixV46SamplerSource::DynamicTable {
                        parameter,
                        offset,
                        index,
                    } => match eval_index(index) {
                        Some(value) => match offset.checked_add(value) {
                            Some(byte) => {
                                format!(
                                    "{} byte={byte:#x}",
                                    slot_info(*parameter, byte / 16, "sampler_dynamic")
                                )
                            }
                            None => format!("sampler_dynamic=<byte overflow param={parameter}>"),
                        },
                        None => format!("sampler_dynamic=<index eval failed param={parameter}>"),
                    },
                    PhoenixV46SamplerSource::Static {
                        index,
                        register,
                        space,
                    } => format!("sampler_static=<index={index} register={register} space={space}>"),
                    PhoenixV46SamplerSource::Immediate { words } => {
                        let w = words
                            .iter()
                            .map(|x| format!("0x{x:08x}"))
                            .collect::<Vec<_>>()
                            .join(",");
                        format!("sampler_immediate=<words=[{w}]>")
                    }
                    PhoenixV46SamplerSource::LoadOnly => {
                        "sampler_loadonly=<point/clamp probe, no heap slot>".to_string()
                    }
                };
                (
                    format!(
                        "texture_slot={} sampler_slot={} visibility={} source={:?} sampler_source={:?}",
                        b.texture, b.sampler, b.visibility, b.source, b.sampler_source
                    ),
                    srv_info,
                    sampler_info,
                )
            }
            None => (
                "binding=<none-shaped pre-loop check>".to_string(),
                String::new(),
                String::new(),
            ),
        };
        eprintln!(
            "[PHOENIX-V46-SAMPLED-FAIL] check={check} err={err} {bdesc} srv_heap={:?} sampler_heap={:?} {srv_info} {sampler_info}",
            st.bindings.srv_heap, st.bindings.sampler_heap
        );
    }

    /// `map_err` adapter naming the failing guard in the trace above.
    fn phoenix_v46_sampled_trace_mapper<'a>(
        &'a self,
        st: &'a PhoenixV36ExecState,
        b: &'a PhoenixV44Texture,
        memory: &'a GuestMemory,
        constants: &'a [AbiBufferStream],
        check: &'static str,
    ) -> impl Fn(GraphicsError) -> GraphicsError + 'a {
        move |e| {
            self.phoenix_v46_sampled_fail_trace(st, Some(b), memory, constants, check, &format!("{e:?}"));
            e
        }
    }

    fn phoenix_v46_sampled(
        &self,
        st: &PhoenixV36ExecState,
        plan: &PhoenixV44Plan,
        device: GraphicsHandle,
        memory: &GuestMemory,
        constants: &[AbiBufferStream],
    ) -> Result<
        Vec<(
            u8,
            u8,
            TextureFormat,
            u32,
            u32,
            Vec<u8>,
            Option<(u64, u64)>,
            SamplerDesc,
        )>,
        GraphicsError,
    > {
        if plan.textures.is_empty() {
            return Ok(Vec::new());
        }
        let (root, layout) = st.bindings.root_signature.as_ref().ok_or_else(|| {
            self.phoenix_v46_sampled_fail_trace(
                st,
                None,
                memory,
                constants,
                "root_signature_missing",
                "InvalidDescriptor",
            );
            GraphicsError::InvalidDescriptor
        })?;
        if *root != plan.root || layout.device != device {
            self.phoenix_v46_sampled_fail_trace(
                st,
                None,
                memory,
                constants,
                "root_signature_mismatch",
                "InvalidDescriptor",
            );
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut out = Vec::new();
        let mut total = 0usize;
        for b in &plan.textures {
            if b.visibility != 5 {
                self.phoenix_v46_sampled_fail_trace(
                    st,
                    Some(b),
                    memory,
                    constants,
                    "visibility",
                    "InvalidDescriptor",
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            let srv = match b.source {
                PhoenixV44Source::NativeTableSrv { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, false).map_err(
                        self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_validate_slot",
                        ),
                    )?;
                    self.phoenix_v46_live_table(st, device, parameter, offset, false).map_err(
                        self.phoenix_v46_sampled_trace_mapper(st, b, memory, constants, "srv_live_table"),
                    )?
                }
                PhoenixV44Source::TableSrv {
                    parameter,
                    offset,
                    register,
                    space,
                    kind: 0,
                    dimension: 4,
                } => {
                    let srv_space = phoenix_v46_table_space(layout, parameter, offset, register, 0, 5)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_table_space",
                        ))?;
                    if srv_space != space {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_table_space_mismatch",
                            "InvalidDescriptor",
                        );
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    self.phoenix_v46_live_table(st, device, parameter, offset, false).map_err(
                        self.phoenix_v46_sampled_trace_mapper(st, b, memory, constants, "srv_live_table"),
                    )?
                }
                // PHOENIX_V70_DYNAMIC_SRV: evaluate the proven index from the
                // live constant streams, then resolve that exact SRV descriptor
                // from the bound SRV heap. No fallback slot is ever substituted.
                PhoenixV44Source::NativeTableSrvDynamic {
                    parameter,
                    offset,
                    index,
                } => {
                    let value = index
                        .eval(|slot, word| {
                            let stream = constants.iter().find(|s| s.slot == slot)?;
                            let at = usize::try_from(word).ok()?.checked_mul(4)?;
                            stream
                                .bytes
                                .get(at..at.checked_add(4)?)
                                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                        })
                        .map_err(|e| {
                            GraphicsError::BackendError(format!("V70 dynamic SRV index: {e}"))
                        })
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_dynamic_index",
                        ))?;
                    let byte = offset.checked_add(value).ok_or_else(|| {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_dynamic_byte_overflow",
                            "InvalidDescriptor",
                        );
                        GraphicsError::InvalidDescriptor
                    })?;
                    if byte % 4 != 0 {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_dynamic_byte_align",
                            "InvalidDescriptor",
                        );
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, false)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_dynamic_native_slot",
                        ))?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, false).map_err(
                        self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_dynamic_validate_slot",
                        ),
                    )?;
                    let srv = self
                        .phoenix_v46_live_table(st, device, parameter, slot, false)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_dynamic_live_table",
                        ))?;
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static COUNT: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            eprintln!(
                                "[PHOENIX-V70-DYNAMIC-SRV] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot}"
                            );
                        }
                    }
                    match srv {
                        Descriptor::Srv { .. }
                        | Descriptor::PhoenixV17MsaaSrv { .. }
                        | Descriptor::SparseTextureSrv { .. } => srv,
                        _ => {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_dynamic_host_kind",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                _ => {
                    self.phoenix_v46_sampled_fail_trace(
                        st,
                        Some(b),
                        memory,
                        constants,
                        "srv_source_unhandled",
                        "InvalidDescriptor",
                    );
                    return Err(GraphicsError::InvalidDescriptor);
                }
            };
            let sampler = match b.sampler_source {
                PhoenixV46SamplerSource::Table {
                    parameter,
                    offset,
                    register,
                    space,
                } => {
                    let sampler_space =
                        phoenix_v46_table_space(layout, parameter, offset, register, 3, 5)
                            .map_err(self.phoenix_v46_sampled_trace_mapper(
                                st,
                                b,
                                memory,
                                constants,
                                "sampler_table_space",
                            ))?;
                    if sampler_space != space {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "sampler_table_space_mismatch",
                            "InvalidDescriptor",
                        );
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    match self
                        .phoenix_v46_live_table(st, device, parameter, offset, true)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_table_live",
                        ))? {
                        Descriptor::Sampler(desc) => desc,
                        _ => {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "sampler_table_host_kind",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                PhoenixV46SamplerSource::NativeTable { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, true).map_err(
                        self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_validate_slot",
                        ),
                    )?;
                    match self
                        .phoenix_v46_live_table(st, device, parameter, offset, true)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_native_live",
                        ))? {
                        Descriptor::Sampler(desc) => desc,
                        _ => {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "sampler_native_host_kind",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                PhoenixV46SamplerSource::Static {
                    index,
                    register,
                    space,
                } => {
                    let w = layout
                        .model
                        .static_samplers
                        .get(index)
                        .ok_or_else(|| {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "sampler_static_missing",
                                "InvalidDescriptor",
                            );
                            GraphicsError::InvalidDescriptor
                        })?;
                    if w[10] != register || w[11] != space || !matches!(w[12], 0 | 5) {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "sampler_static_space",
                            "InvalidDescriptor",
                        );
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    phoenix_v46_static_sampler(w).map_err(self.phoenix_v46_sampled_trace_mapper(
                        st,
                        b,
                        memory,
                        constants,
                        "sampler_static_decode",
                    ))?
                }
                PhoenixV46SamplerSource::Immediate { words } => {
                    phoenix_v46_immediate_sampler(&words).map_err(
                        self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_immediate_decode",
                        ),
                    )?
                }
                PhoenixV46SamplerSource::LoadOnly => SamplerDesc::point_clamp(),
                // PHOENIX_V70_DYNAMIC_SAMPLER: evaluate the proven index from
                // the live constant streams, then resolve that exact sampler
                // descriptor from the bound sampler heap. No fallback slot.
                PhoenixV46SamplerSource::DynamicTable {
                    parameter,
                    offset,
                    index,
                } => {
                    let value = index
                        .eval(|slot, word| {
                            let stream = constants.iter().find(|s| s.slot == slot)?;
                            let at = usize::try_from(word).ok()?.checked_mul(4)?;
                            stream
                                .bytes
                                .get(at..at.checked_add(4)?)
                                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                        })
                        .map_err(|e| {
                            GraphicsError::BackendError(format!("V70 dynamic sampler index: {e}"))
                        })
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_dynamic_index",
                        ))?;
                    let byte = offset.checked_add(value).ok_or_else(|| {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "sampler_dynamic_byte_overflow",
                            "InvalidDescriptor",
                        );
                        GraphicsError::InvalidDescriptor
                    })?;
                    if byte % 4 != 0 {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "sampler_dynamic_byte_align",
                            "InvalidDescriptor",
                        );
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, true)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_dynamic_native_slot",
                        ))?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, true).map_err(
                        self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_dynamic_validate_slot",
                        ),
                    )?;
                    let desc = match self
                        .phoenix_v46_live_table(st, device, parameter, slot, true)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "sampler_dynamic_live",
                        ))? {
                        Descriptor::Sampler(desc) => desc,
                        _ => {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "sampler_dynamic_host_kind",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    };
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        static COUNT: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            eprintln!(
                                "[PHOENIX-V70-DYNAMIC-SAMPLER] parameter={parameter} index={value:#x} byte={byte:#x} slot={slot}"
                            );
                        }
                    }
                    desc
                }
            };
            phoenix_v46_validate_sampler(&sampler).map_err(self.phoenix_v46_sampled_trace_mapper(
                st,
                b,
                memory,
                constants,
                "sampler_validate",
            ))?;
            let (format, width, height, bytes, content_hash) = match srv {
                Descriptor::Srv {
                    resource,
                    format,
                    level,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_target_alias",
                            "ResourceLifetimeViolation",
                        );
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    // Ordinary resources go through the device/state
                    // checks below. Placed resources (wr114 slot100:
                    // phoenix_v16_msaa registry, never in `resources`)
                    // resolve by the same identity the guest-record
                    // parser searches (device/base/extent/format,
                    // single-sample, non-depth, level 0) and then fall
                    // through to the read path, whose placed arm
                    // (textured_execute.rs) reads the level directly.
                    if let Some(r) = self.resources.get(&resource) {
                        if r.device != device
                            || (r.state.0 != 0
                                && (r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                                    || r.state.0 & !READ_STATES != 0))
                        {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_resource_state",
                                "ResourceLifetimeViolation",
                            );
                            return Err(GraphicsError::ResourceLifetimeViolation);
                        }
                    } else if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
                        let expected_dxgi = match format {
                            TextureFormat::Rgba8Unorm => 28,
                            TextureFormat::R8Unorm => 61,
                            TextureFormat::A8Unorm => 65,
                            TextureFormat::Rgba16Float => 10,
                            _ => 0,
                        };
                        if entry.device != device {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_placed_device",
                                "ResourceLifetimeViolation",
                            );
                            return Err(GraphicsError::ResourceLifetimeViolation);
                        }
                        if entry.desc.depth || entry.desc.samples != 1 || level != 0 {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_placed_shape",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                        if u32::from_le_bytes(entry.desc.clear[..4].try_into().unwrap())
                            != expected_dxgi
                        {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_placed_format",
                                "InvalidDescriptor",
                            );
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                        if entry.state.0 != 0
                            && (entry.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                                || entry.state.0 & !READ_STATES != 0)
                        {
                            self.phoenix_v46_sampled_fail_trace(
                                st,
                                Some(b),
                                memory,
                                constants,
                                "srv_placed_state",
                                "ResourceLifetimeViolation",
                            );
                            return Err(GraphicsError::ResourceLifetimeViolation);
                        }
                        static PLACED_TRACE: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if PLACED_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                            eprintln!(
                                "[PHOENIX-V46-SAMPLED-PLACED] resource={resource:?} base={:#x} extent={}x{} format={format:?} level={level}",
                                entry.desc.base, entry.desc.width, entry.desc.height
                            );
                        }
                    } else {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_resource_missing",
                            "InvalidResourceHandle",
                        );
                        return Err(GraphicsError::InvalidResourceHandle);
                    }
                    self.read_sampled_texture_level_with_hash(resource, memory, format, level)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_read_level",
                        ))?
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 87,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_target_alias_msaa87",
                            "ResourceLifetimeViolation",
                        );
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let (f, w, h, b) = self
                        .phoenix_v370_sample_bgra(resource, device, memory)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_read_bgra87",
                        ))?;
                    (f, w, h, b, None)
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 65,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        self.phoenix_v46_sampled_fail_trace(
                            st,
                            Some(b),
                            memory,
                            constants,
                            "srv_target_alias_msaa65",
                            "ResourceLifetimeViolation",
                        );
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let (f, w, h, b) = self
                        .phoenix_v369_sample_alpha(resource, device, memory)
                        .map_err(self.phoenix_v46_sampled_trace_mapper(
                            st,
                            b,
                            memory,
                            constants,
                            "srv_read_alpha65",
                        ))?;
                    (f, w, h, b, None)
                }
                Descriptor::SparseTextureSrv {
                    _address: address,
                    _bytes: bytes_len,
                    _format: tex_format,
                    _dimension: dimension,
                    _width: width,
                    _height: height,
                } => {
                    // Sparse A8 strip over a live guest span with no
                    // owning Xenora resource: same live-read expansion
                    // as the textured paths. No target aliasing check is
                    // possible or needed (there is no resource handle);
                    // the shape gate and the live guest read are the
                    // provenance checks.
                    let (f, w, h, b) = Self::read_sparse_texture_srv_level(
                        memory,
                        address,
                        bytes_len,
                        tex_format,
                        dimension,
                        width,
                        height,
                    )
                    .map_err(self.phoenix_v46_sampled_trace_mapper(
                        st,
                        b,
                        memory,
                        constants,
                        "srv_read_sparse",
                    ))?;
                    (f, w, h, b, None)
                }
                // A real null SRV has specific per-format behavior. No fake
                // black texture is substituted for unknown/missing views.
                _ => {
                    self.phoenix_v46_sampled_fail_trace(
                        st,
                        Some(b),
                        memory,
                        constants,
                        "srv_host_kind_unsupported",
                        "Unsupported(\"V46 unsupported sampled view\")",
                    );
                    return Err(GraphicsError::Unsupported("V46 unsupported sampled view"));
                }
            };
            if !matches!(
                format,
                TextureFormat::Rgba8Unorm
                    | TextureFormat::R8Unorm
                    | TextureFormat::A8Unorm
                    | TextureFormat::Rgba16Float
                    | TextureFormat::Bc3Unorm
                    | TextureFormat::Bc7Unorm
            ) || width == 0
                || height == 0
                || width > 4096
                || height > 4096
                || bytes.len() != format.level_size(width, height)
            {
                self.phoenix_v46_sampled_fail_trace(
                    st,
                    Some(b),
                    memory,
                    constants,
                    "srv_format_gate",
                    &format!(
                        "InvalidDescriptor format={format:?} extent={width}x{height} bytes={}",
                        bytes.len()
                    ),
                );
                return Err(GraphicsError::InvalidDescriptor);
            }
            total = total
                .checked_add(bytes.len())
                .filter(|v| *v <= 128 * 1024 * 1024)
                .ok_or_else(|| {
                    self.phoenix_v46_sampled_fail_trace(
                        st,
                        Some(b),
                        memory,
                        constants,
                        "srv_total_budget",
                        "InvalidDescriptor",
                    );
                    GraphicsError::InvalidDescriptor
                })?;
            out.push((
                b.texture,
                b.sampler,
                format,
                width,
                height,
                bytes,
                content_hash,
                sampler,
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v46_placed_srv_sampled_resolution_succeeds() {
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&28u32.to_le_bytes());
    let placed = g
        .create_phoenix_v16_msaa(
            device,
            PhoenixV16MsaaDesc {
                base: 0x10_0000,
                bytes: 32,
                width: 4,
                height: 2,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    g.create_shader_resource_view(
        placed,
        &ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        start,
    )
    .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Rts0Range {
                kind: 0,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.srv_heap = Some(heap.id);
    st.bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
    st.bindings.table_revisions[0] = Some(g.descriptor_heap(heap).unwrap().revision);
    let plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![],
        textures: vec![PhoenixV44Texture {
            texture: 0,
            sampler: 0,
            visibility: 5,
            source: PhoenixV44Source::NativeTableSrv {
                parameter: 0,
                offset: 0,
            },
            sampler_source: PhoenixV46SamplerSource::LoadOnly,
        }],
        color: 28,
        additional_formats: vec![],
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10_0000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let pattern: Vec<u8> = (0..32u8).collect();
    memory.write_bytes(0x10_0000, &pattern).unwrap();
    let out = g.phoenix_v46_sampled(&st, &plan, device, &memory, &[]);
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    let out = out.unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].2, TextureFormat::Rgba8Unorm);
    assert_eq!((out[0].3, out[0].4), (4, 2));
    assert_eq!(out[0].5, pattern);
}

#[cfg(test)]
#[test]
fn phoenix_v46_placed_a8_srv_sampled_resolution_succeeds() {
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&65u32.to_le_bytes());
    let placed = g
        .create_phoenix_v16_msaa(
            device,
            PhoenixV16MsaaDesc {
                base: 0x10_0000,
                bytes: 32,
                width: 4,
                height: 2,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let start = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
    g.create_shader_resource_view(
        placed,
        &ShaderResourceViewDesc {
            format: 65,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        },
        start,
    )
    .unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Rts0Range {
                kind: 0,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let mut st = PhoenixV36ExecState::new();
    st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
    st.bindings.srv_heap = Some(heap.id);
    st.bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
    st.bindings.table_revisions[0] = Some(g.descriptor_heap(heap).unwrap().revision);
    let plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![],
        textures: vec![PhoenixV44Texture {
            texture: 0,
            sampler: 0,
            visibility: 5,
            source: PhoenixV44Source::NativeTableSrv {
                parameter: 0,
                offset: 0,
            },
            sampler_source: PhoenixV46SamplerSource::LoadOnly,
        }],
        color: 28,
        additional_formats: vec![],
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x10_0000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    let pattern: Vec<u8> = (0..8u8).collect();
    memory.write_bytes(0x10_0000, &pattern).unwrap();
    let out = g.phoenix_v46_sampled(&st, &plan, device, &memory, &[]);
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    let out = out.unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].2, TextureFormat::A8Unorm);
    assert_eq!((out[0].3, out[0].4), (4, 2));
    assert_eq!(out[0].5, pattern);
}

#[cfg(test)]
#[test]
fn phoenix_v46_missing_and_foreign_placed_srv_still_refused() {
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(true));
    let mut g = GraphicsContext::new();
    let device = g.create_device().unwrap();
    let other_device = g.create_device().unwrap();
    g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
    let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let model = Rts0RootSignature {
        version: 2,
        flags: 0,
        static_samplers: vec![],
        parameters: vec![Rts0Parameter {
            visibility: 5,
            binding: Binding::Table(vec![Rts0Range {
                kind: 0,
                count: 1,
                register: 0,
                space: 0,
                flags: 0,
                offset: 0,
            }]),
        }],
    };
    let root = g.create_com_root_signature_model(device, model).unwrap();
    let plan = PhoenixV44Plan {
        topology: crate::pipeline_stream::PrimitiveTopology::Triangle,
        root,
        bindings: vec![],
        textures: vec![PhoenixV44Texture {
            texture: 0,
            sampler: 0,
            visibility: 5,
            source: PhoenixV44Source::NativeTableSrv {
                parameter: 0,
                offset: 0,
            },
            sampler_source: PhoenixV46SamplerSource::LoadOnly,
        }],
        color: 28,
        additional_formats: vec![],
        depth: 0,
        depth_state: [8, 0],
        stencil: [0; 7],
    };
    let make_st = |g: &GraphicsContext, heap: GraphicsHandle| {
        let mut st = PhoenixV36ExecState::new();
        st.bindings.root_signature = Some((root, g.root_signatures[&root].clone()));
        st.bindings.srv_heap = Some(heap.id);
        st.bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        st.bindings.table_revisions[0] = Some(g.descriptor_heap(heap).unwrap().revision);
        st
    };
    let memory = GuestMemory::new();
    // Genuinely missing: descriptor names a handle in neither store.
    let fake = g.allocate_handle();
    let _ = g
        .descriptor_heaps
        .get_mut(&heap.id)
        .unwrap()
        .slots
        .set(
            0,
            Some(Descriptor::Srv {
                resource: fake,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            }),
        );
    let st = make_st(&g, heap);
    let missing = g.phoenix_v46_sampled(&st, &plan, device, &memory, &[]);
    // Foreign placed entry: registered on another device.
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&28u32.to_le_bytes());
    let foreign = g
        .create_phoenix_v16_msaa(
            other_device,
            PhoenixV16MsaaDesc {
                base: 0x20_0000,
                bytes: 32,
                width: 4,
                height: 2,
                samples: 1,
                mip_levels: 1,
                depth: false,
                clear,
            },
        )
        .unwrap();
    let foreign_heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
    let _ = g
        .descriptor_heaps
        .get_mut(&foreign_heap.id)
        .unwrap()
        .slots
        .set(
            0,
            Some(Descriptor::Srv {
                resource: foreign,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            }),
        );
    let st2 = make_st(&g, foreign_heap);
    let foreign_result = g.phoenix_v46_sampled(&st2, &plan, device, &memory, &[]);
    PHOENIX_V64_TEST_ENABLED.with(|c| c.set(false));
    assert_eq!(missing, Err(GraphicsError::InvalidResourceHandle));
    assert_eq!(
        foreign_result,
        Err(GraphicsError::ResourceLifetimeViolation)
    );
}
