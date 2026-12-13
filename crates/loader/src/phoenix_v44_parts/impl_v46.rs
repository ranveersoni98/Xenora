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
        self.resolve_table(
            &st.bindings,
            RequiredTableBinding {
                parameter,
                descriptor_offset: offset,
            },
            Some(heap),
        )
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
        let (root, layout) = st
            .bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if *root != plan.root || layout.device != device {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut out = Vec::new();
        let mut total = 0usize;
        for b in &plan.textures {
            if b.visibility != 5 {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let srv = match b.source {
                PhoenixV44Source::NativeTableSrv { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, false)?;
                    self.phoenix_v46_live_table(st, device, parameter, offset, false)?
                }
                PhoenixV44Source::TableSrv {
                    parameter,
                    offset,
                    register,
                    space,
                    kind: 0,
                    dimension: 4,
                } => {
                    if phoenix_v46_table_space(layout, parameter, offset, register, 0, 5)? != space
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    self.phoenix_v46_live_table(st, device, parameter, offset, false)?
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
                        })?;
                    let byte = offset
                        .checked_add(value)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if byte % 4 != 0 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, false)?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, false)?;
                    let srv = self.phoenix_v46_live_table(st, device, parameter, slot, false)?;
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
                        _ => return Err(GraphicsError::InvalidDescriptor),
                    }
                }
                _ => return Err(GraphicsError::InvalidDescriptor),
            };
            let sampler = match b.sampler_source {
                PhoenixV46SamplerSource::Table {
                    parameter,
                    offset,
                    register,
                    space,
                } => {
                    if phoenix_v46_table_space(layout, parameter, offset, register, 3, 5)? != space
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, offset, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    desc
                }
                PhoenixV46SamplerSource::NativeTable { parameter, offset } => {
                    phoenix_v64_validate_slot(layout, parameter, offset, 5, true)?;
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, offset, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    desc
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
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if w[10] != register || w[11] != space || !matches!(w[12], 0 | 5) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    phoenix_v46_static_sampler(w)?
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
                        })?;
                    let byte = offset
                        .checked_add(value)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    if byte % 4 != 0 {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let slot = phoenix_v64_native_slot(layout, parameter, byte / 4, 5, true)?;
                    phoenix_v64_validate_slot(layout, parameter, slot, 5, true)?;
                    let Descriptor::Sampler(desc) =
                        self.phoenix_v46_live_table(st, device, parameter, slot, true)?
                    else {
                        return Err(GraphicsError::InvalidDescriptor);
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
            phoenix_v46_validate_sampler(&sampler)?;
            let (format, width, height, bytes, content_hash) = match srv {
                Descriptor::Srv {
                    resource,
                    format,
                    level,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let r = self
                        .resources
                        .get(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if r.device != device
                        || (r.state.0 != 0
                            && (r.state.0 & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                                || r.state.0 & !READ_STATES != 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    self.read_sampled_texture_level_with_hash(resource, memory, format, level)?
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 87,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let (f, w, h, b) = self.phoenix_v370_sample_bgra(resource, device, memory)?;
                    (f, w, h, b, None)
                }
                Descriptor::PhoenixV17MsaaSrv {
                    resource,
                    format: 65,
                } => {
                    if st.target_handle == Some(resource) || st.depth_target == Some(resource) {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let (f, w, h, b) = self.phoenix_v369_sample_alpha(resource, device, memory)?;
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
                    )?;
                    (f, w, h, b, None)
                }
                // A real null SRV has specific per-format behavior. No fake
                // black texture is substituted for unknown/missing views.
                _ => return Err(GraphicsError::Unsupported("V46 unsupported sampled view")),
            };
            if !matches!(
                format,
                TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm | TextureFormat::Rgba16Float
            ) || width == 0
                || height == 0
                || width > 4096
                || height > 4096
                || bytes.len() != format.level_size(width, height)
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            total = total
                .checked_add(bytes.len())
                .filter(|v| *v <= 128 * 1024 * 1024)
                .ok_or(GraphicsError::InvalidDescriptor)?;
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
