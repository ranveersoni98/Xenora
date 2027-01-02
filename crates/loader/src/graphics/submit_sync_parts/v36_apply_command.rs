impl PhoenixV36ExecState {
    /// Copy only the visible rows. A full-width source covering the viewport
    /// replaces every pixel, so no clear-color initialization is needed.
    fn capture_target(&mut self, source: &[u8], width: usize) {
        let (w, h) = self.viewport;
        let bytes = w * h * 4;
        let frame = if width == w && source.len() >= bytes {
            let mut frame = self.rendered_output.take().map(|(_, v)| v).unwrap_or_default();
            let visible = &source[..bytes];
            if frame.as_slice() != visible {
                frame.clear();
                frame.extend_from_slice(visible);
            }
            frame
        } else {
            let mut frame = self.clear_color.repeat(w * h);
            GraphicsContext::copy_rgba_rows(source, width, &mut frame, w);
            frame
        };
        self.rendered_output = Some((self.viewport, frame));
    }
}

#[test]
fn capture_target_refreshes_extent_and_last_byte() {
    let mut state = PhoenixV36ExecState::new();
    state.viewport = (2, 1);
    state.capture_target(&[1; 8], 2);
    state.viewport = (1, 2);
    state.capture_target(&[1; 12], 1);
    assert_eq!(state.rendered_output.as_ref().unwrap().0, (1, 2));
    let mut source = [1; 8];
    source[7] = 2;
    state.capture_target(&source, 1);
    assert_eq!(state.rendered_output.unwrap().1, source);
}

#[test]
fn capture_target_reuses_full_frame_and_pads_short_rows() {
    let mut state = PhoenixV36ExecState::new();
    state.viewport = (2, 2);
    state.clear_color = [9; 4];
    state.capture_target(&[1; 24], 2);
    let old = state.rendered_output.as_ref().unwrap().1.as_ptr();
    state.capture_target(&[2; 16], 2);
    let (_, pixels) = state.rendered_output.as_ref().unwrap();
    assert_eq!(pixels.as_ptr(), old);
    assert_eq!(pixels, &[2; 16]);
    state.capture_target(&[3; 8], 1);
    assert_eq!(state.rendered_output.unwrap().1, [[3; 4], [9; 4]].concat().repeat(2));
}

#[cfg(test)]
std::thread_local! {
    /// Draw-arm active-pipeline resolutions, counted per thread so parallel
    /// tests cannot observe each other's draws.
    static ACTIVE_PIPELINE_LOOKUPS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_active_pipeline_lookup_count() {
    ACTIVE_PIPELINE_LOOKUPS.with(|count| count.set(0));
}

#[cfg(test)]
fn active_pipeline_lookup_count() -> usize {
    ACTIVE_PIPELINE_LOOKUPS.with(std::cell::Cell::get)
}

/// Resolve the list's active pipeline entry from the per-step snapshot.
///
/// A draw arm resolves this once and reuses the borrow. The snapshot values
/// are `Arc`s, so repeating the map lookup per branch and cloning the `Arc`
/// only to end the borrow is wasted work. Under `cfg(test)` the number of
/// resolutions is counted so a test can pin one lookup per draw.
fn resolve_active_pipeline_entry<'a>(
    active: Option<GraphicsHandle>,
    snapshot: &'a PipelineMap,
) -> Option<&'a Arc<Rdna2PipelineEntry>> {
    #[cfg(test)]
    ACTIVE_PIPELINE_LOOKUPS.with(|count| count.set(count.get() + 1));
    active.and_then(|handle| snapshot.get(&handle))
}

impl GraphicsContext {
    // These commands only mutate execution state. Borrow their vectors
    // directly from the recorded list, including during replay.
    fn apply_root_binding(
        &self,
        ctx: &PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        cmd: &GraphicsCommand,
        validation: &mut TableValidation,
    ) -> Result<(), GraphicsError> {
        match cmd {
            GraphicsCommand::SetDescriptorHeaps { heaps } => {
                let (mut srv_heap, mut sampler_heap) = (None, None);
                for &heap in heaps {
                    match self.descriptor_heap(heap)?.heap_type {
                        DescriptorHeapType::CbvSrvUav => srv_heap = Some(heap.id),
                        DescriptorHeapType::Sampler => sampler_heap = Some(heap.id),
                    }
                }
                // Changing the heaps invalidates tables bound in the old
                // ones; setting the same heaps again keeps them.
                if (srv_heap, sampler_heap) != (st.bindings.srv_heap, st.bindings.sampler_heap) {
                    st.bindings.clear_tables();
                }
                st.bindings.srv_heap = srv_heap;
                st.bindings.sampler_heap = sampler_heap;
            }
            GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                validation.last = None;
                let layout = self
                    .root_signatures
                    .get(root_signature)
                    .ok_or(GraphicsError::InvalidDescriptor)?
                    .clone();
                // Static sampler records were validated at creation and stay in
                // the model; a draw that never references one is unaffected.
                if layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "root signature belongs to another device",
                    ));
                }
                // Console COM layouts preserve equivalent bindings. The
                // authored texture ABI invalidates tables on identity change.
                if !st
                    .bindings
                    .root_signature
                    .as_ref()
                    .is_some_and(|(handle, bound)| {
                        handle == root_signature
                            || (layout.preserve_equal_com_layout && bound == &layout)
                    })
                {
                    st.bindings.clear_root_bindings();
                }
                st.bindings.root_signature = Some((*root_signature, layout));
            }
            GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Table(ranges) = &parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                // The codec rejects empty and mixed-kind tables at creation
                // (root_signature_codec.rs), so the first range decides the
                // heap type; the guard keeps a directly constructed model
                // from panicking here instead of failing closed.
                let Some(first_range) = ranges.first() else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let sampler_table = first_range.kind == 3;
                let bound_heap = if sampler_table {
                    st.bindings.sampler_heap
                } else {
                    st.bindings.srv_heap
                };
                // The base must name an aligned slot of the bound heap of
                // the table's type, and every descriptor in every range
                // must fit that heap. Descriptor contents are read at the
                // draw so destroying or rewriting a slot is observed then.
                // Console guests pass the guest-address form of the base
                // (see `decode_root_table_base`); the canonical GPU form is
                // what gets stored, so draw-time resolution decodes it in
                // the one space it expects.
                let (heap_id, index, canonical_base) = self
                    .decode_root_table_base(base.0)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if bound_heap != Some(heap_id) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let heap = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if heap.device != ctx.device || layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "descriptor binding belongs to another device",
                    ));
                }
                let key = (*root_parameter_index, heap_id, index);
                if validation.last != Some(key) {
                    Self::validate_table_capacity(ranges, index, heap.slots.len())?;
                    #[cfg(test)]
                    {
                        validation.scans += 1;
                    }
                    self.check_table_descriptors_live(heap, ranges, index)?;
                    validation.last = Some(key);
                }
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    // First 1024 binds log as before; past the cap, log only
                    // wrap transitions (index below the last traced/sampled
                    // index) and every 216th bind, so bind progression past
                    // ~present 1007 stays visible without flooding. Diagnostic
                    // only: no effect on the bind itself below.
                    static TABLE_BIND_TRACE: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    static TABLE_BIND_LAST_INDEX: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(usize::MAX);
                    static TABLE_BIND_WRAP_COUNT: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    let bind =
                        TABLE_BIND_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let prev = TABLE_BIND_LAST_INDEX.load(std::sync::atomic::Ordering::Relaxed);
                    let is_wrap =
                        prev != usize::MAX && table_bind_wrap_detected(prev, index);
                    if is_wrap {
                        let wraps =
                            TABLE_BIND_WRAP_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                + 1;
                        eprintln!(
                            "[PHOENIX-V44-TABLE-BIND-WRAP] bind={bind} from={prev} to={index} wraps={wraps}"
                        );
                    }
                    let sampled = bind % 216 == 0;
                    if bind <= 1024 || sampled {
                        eprintln!(
                            "[PHOENIX-V44-TABLE-BIND] parameter={} raw={:#x} heap={heap_id} index={index} canonical={canonical_base:?} ranges={}",
                            *root_parameter_index as usize,
                            base.0,
                            ranges.len()
                        );
                    }
                    if is_wrap || bind <= 1024 || sampled {
                        TABLE_BIND_LAST_INDEX.store(index, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let parameter = *root_parameter_index as usize;
                st.bindings.tables[parameter] = Some(canonical_base);
                st.bindings.table_revisions[parameter] = Some(heap.revision);
            }
            GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Constants { count, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let end = dest_offset
                    .checked_add(values.len() as u32)
                    .filter(|&end| end <= count)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let _ = end;
                let slot = st
                    .bindings
                    .root_constants
                    .entry(*root_parameter_index as usize)
                    .or_insert_with(|| vec![0u32; count as usize]);
                let start = *dest_offset as usize;
                slot[start..start + values.len()].copy_from_slice(values);
                st.bindings
                    .phoenix_v44_written
                    .entry(*root_parameter_index as usize)
                    .or_default()
                    .extend(*dest_offset..end);
            }
            _ => unreachable!("expected a root binding command"),
        }
        Ok(())
    }

    /// Apply one recorded command to the executing list state.
    ///
    /// Returns `Ok(false)` only for an unmet `WaitValue`: the caller either
    /// suspends (cooperative V36 queue) or fails (synchronous executor). Any
    /// `Ok(true)` command is fully applied; a resumed cursor never re-runs it.
    /// The `Copy`-payload state-bind and barrier variants handled by
    /// `phoenix_v36_apply_command_at` never reach this clone path.
    fn phoenix_v36_apply_command(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        cmd: &GraphicsCommand,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        let queue = ctx.queue;
        let list = ctx.list;
        let backend_id = ctx.backend_id;
        let memory = ctx.memory_access.read();
        // Draw/dispatch bind resolution re-reads bound heap guest
        // records first: plain guest stores between binds are invisible
        // to the host slot mirror (and to its revision), so without this
        // the draw resolves the descriptor the slot held at bind time.
        if matches!(
            cmd,
            GraphicsCommand::DrawInstanced { .. }
                | GraphicsCommand::DrawIndexedInstanced { .. }
                | GraphicsCommand::Dispatch { .. }
                | GraphicsCommand::ExecuteIndirect { .. }
                | GraphicsCommand::DrawAbiGeometry { .. }
        ) {
            self.remirror_bound_descriptor_tables(&mut st.bindings, memory);
        }
        match cmd {
            GraphicsCommand::BuildAccelerationStructures(batch) => {
                self.execute_ray_builds(memory,batch)?;
            }
            GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            } => {
                let satisfied = Self::guest_wait_met(memory, *address, *width, *comparison, *value, *mask)?;
                if let Some(n) = submit_sync_log_sample(&V30_WAIT_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WAIT] count={n} address={address:#x} width={width} op={comparison} reference={value:#x} mask={mask:#x} satisfied={satisfied}"
                    );
                }
                // The current queue is synchronous. Never skip an unmet wait or
                // spin while the guest thread cannot publish its next store.
                // The cooperative V36 queue suspends the list instead.
                if !satisfied {
                    return Ok(false);
                }
            }
            GraphicsCommand::PhoenixV33bTimestamp { address, width } => {
                // Bottom-of-pipe timestamp: never stored at its place. The
                // store is deferred to flight completion
                // (`phoenix_v36_flush_pending_timestamps`, run when the
                // list's last command applies, immediately before
                // `phoenix_v36_finish_list` retires the submission), so a
                // list suspended after this command cannot publish it
                // early to a title CPU polling it without a fence. Only
                // the live-memory and alignment admission stays here;
                // the store arithmetic is rechecked at the flush.
                let PhoenixV27Memory::Live(_) = &ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V33B timestamp requires live memory",
                    ));
                };
                if !matches!(*width, 4 | 8) || *address == 0 || !address.is_multiple_of(u64::from(*width)) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            } => {
                let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V30 immediate write requires live guest memory",
                    ));
                };
                Self::phoenix_v33_store(&mut self.resources, m, *address, *width, *value)?;
                if let Some(n) = submit_sync_log_sample(&V30_WRITE_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WRITE] count={n} address={address:#x} width={width} value={value:#x}"
                    );
                }
            }
            GraphicsCommand::Dispatch {
                pipeline,
                group_count_x,
                group_count_y,
                group_count_z,
            } => {
                // Concurrent-run classification (see
                // `classify_concurrent_dispatch_run`): at a run's first
                // work-bearing dispatch, look ahead over the recorded
                // list — barriers between dispatches stay recorded
                // commands applied in order below, this only decides
                // the encoding a future executor must pick and notes
                // eligible runs once. Indirect-expanded dispatches
                // reach this arm with the `ExecuteIndirect` command at
                // `command_index`, so they classify `Serial` here and
                // are noted at their expansion site instead. The scan
                // is bounded (threshold-capped, no allocation) and the
                // borrow ends before the apply call.
                if dispatch_args_ask_for_work(&[*group_count_x, *group_count_y, *group_count_z]) {
                    let threshold = concurrent_dispatch_threshold();
                    let (encoding, lookahead) = self
                        .command_lists
                        .get(&ctx.list)
                        .map_or(
                            (DispatchRunEncoding::Serial, 0),
                            |recorded| {
                                classify_concurrent_dispatch_run(
                                    &recorded.commands,
                                    command_index,
                                    threshold,
                                )
                            },
                        );
                    if encoding == DispatchRunEncoding::Concurrent {
                        note_concurrent_dispatch_run(ctx.list, lookahead, threshold);
                    }
                }
                Self::phoenix_v36_apply_dispatch(
                    ctx,
                    *pipeline,
                    [*group_count_x, *group_count_y, *group_count_z],
                    st.active_rdna2_pipeline,
                    &st.bindings,
                )?;
            }
            GraphicsCommand::ExecuteIndirect {
                signature,
                max_count,
                arg_buffer,
                arg_offset,
                count_buffer,
                flags,
                bound_pipeline_snapshot,
            } => {
                // Production lists reach the helper through the
                // CopyPayload arm in `phoenix_v36_apply_command_at`;
                // this arm is the same helper for direct callers,
                // exactly as `Dispatch` is applied here.
                self.phoenix_v36_apply_execute_indirect(
                    ctx,
                    st,
                    *signature,
                    *max_count,
                    *arg_buffer,
                    *arg_offset,
                    *count_buffer,
                    *flags,
                    *bound_pipeline_snapshot,
                    command_index,
                )?;
            }
            GraphicsCommand::DrawProvisionedDxilTriangle => {
                if !st.dxil_root
                    || !st.dxil_triangle
                    || backend_id != GraphicsBackendId::MetalNative
                    || ctx.list_type != CommandListType::Direct
                    || self.queues[&queue].device != ctx.device
                    || self.queues[&queue].list_type != CommandListType::Direct
                {
                    return Err(GraphicsError::Unsupported("DXIL triangle state or backend"));
                }
                let id = st
                    .dxil_id
                    .ok_or(GraphicsError::Unsupported("no DXIL pipeline"))?;
                let h = st.dxil_target.ok_or(GraphicsError::InvalidResourceHandle)?;
                let provider = self
                    .provisioned_dxil
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                if id as usize >= provider.pairs.len() {
                    return Err(GraphicsError::Unsupported("unprovisioned DXIL pipeline"));
                }
                let renderer = Arc::clone(&provider.render);
                let r = self
                    .resources
                    .get_mut(&h)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, hh) = st.viewport;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                    || w != r.desc.width as usize
                    || hh != r.desc.height as usize
                    || w == 0
                    || hh == 0
                    || w > 256
                    || hh > 256
                    || r.data.len() != w * hh * 4
                    || st.scissor.is_some_and(|v| v != (0, 0, w as i32, hh as i32))
                {
                    return Err(GraphicsError::Unsupported(
                        "DXIL triangle target or scissor",
                    ));
                }
                let pixels = renderer(id, st.viewport, &r.data)?;
                if pixels.len() != r.data.len() {
                    return Err(GraphicsError::BackendError(
                        "DXIL renderer returned wrong pixel length".into(),
                    ));
                }
                r.data.copy_from_slice(&pixels);
                st.rendered_output = Some((st.viewport, pixels));
                st.pending_clear = false;
                st.draw_count += 1;
            }
            GraphicsCommand::PhoenixV366ColorClear { target, color } => {
                let r = self
                    .resources
                    .get(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.guest_backing_addr.is_some()
                    || r.desc.mip_levels != 1
                    || r.desc.depth_or_array_size != 1
                    || self.swizzle_modes.contains_key(target)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let callback = self
                    .phoenix_v36_6_color_clear
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                let raw = callback(
                    r.dxgi_format,
                    [r.desc.width as usize, r.desc.height as usize],
                    *color,
                )?;
                if raw.len() != r.data.len() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let fmt = r.dxgi_format;
                let raw_len = raw.len();
                // Lengths are equal (checked above), so move the owned
                // clear buffer in place of the old contents instead of
                // copying the full frame; the replaced allocation drops here.
                drop(std::mem::replace(
                    &mut self.resources.get_mut(target).unwrap().data,
                    raw,
                ));
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    st.rendered_output = None;
                }
                st.phoenix_v18_attachment_work = true;
                if let Some(n) = submit_sync_log_sample(&RAW_CLEAR_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V36.6-RAW-CLEAR] count={n} target={target:?} format={fmt} bytes={raw_len}"
                    );
                }
            }
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                self.phoenix_v368_execute_resolve(*dst, *src, ctx.device, memory)?;
                st.phoenix_v18_attachment_work = true;
                if st.target_handle == Some(*dst) {
                    st.rendered_output = None;
                    st.pending_clear = false;
                }
            }
            GraphicsCommand::PhoenixV18AttachmentClear { target, clear } => {
                self.phoenix_v18_execute_clear(*target, *clear, memory)?;
                st.phoenix_v18_attachment_work = true;
            }
            GraphicsCommand::ClearRenderTarget { target, color } => {
                let scope = ctx.list_type == CommandListType::Direct
                    && phoenix_v36_4_display_clear_enabled()
                    && self.command_lists.get(&list).is_some_and(|l| {
                        phoenix_v36_4_clear_scope(&l.commands, command_index, *target)
                    });
                let resource = self
                    .resources
                    .get_mut(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                phoenix_v36_4_clear_pixels(resource, *color, scope, &mut ctx.memory_access)?;
                // ClearRenderTargetView names its target independently of OM.
                // Publish only after the whole list has completed successfully.
                if !self.swapchains.is_empty() {
                    st.explicit_clears.insert(*target);
                }
                // A clear of the bound target replaces the frame the
                // execution reports, and it counts as the clear of that
                // bind, so the bind does not clear the target again.
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    let width = resource.desc.width as usize;
                    st.capture_target(&resource.data, width);
                }
            }
            GraphicsCommand::CopyBufferRegion {
                dst,
                dst_offset,
                src,
                src_offset,
                num_bytes,
            } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let bytes =
                    usize::try_from(*num_bytes).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let src_offset =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                // Live guest-backed copies must observe preceding barriers.
                let destination = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if matches!(&ctx.memory_access, PhoenixV27Memory::Live(_)) {
                    let source = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let read_states = phoenix_v27_copy_source_read_states();
                    if destination.state != ResourceStates::COPY_DEST
                        || source.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                        || source.state.0 & !read_states != 0
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
                let mut buf = vec![0u8; bytes];
                {
                    let src_resource = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    Self::read_resource(src_resource, memory, src_offset, &mut buf)?;
                }
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let dst_offset =
                    usize::try_from(*dst_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let end = dst_offset
                    .checked_add(bytes)
                    .filter(|&end| end <= dst_resource.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                ctx.memory_access
                    .write_buffer(dst_resource, dst_offset, &buf)?;
                dst_resource.data[dst_offset..end].copy_from_slice(&buf);
            }
            GraphicsCommand::CopyResource { dst, src } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let dst_resource = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_resource = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let read_states = phoenix_v27_copy_source_read_states();
                if dst_resource.state != ResourceStates::COPY_DEST
                    || src_resource.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                    || src_resource.state.0 & !read_states != 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let mut buf = vec![0u8; dst_resource.data.len()];
                Self::read_resource(src_resource, memory, 0, &mut buf)?;
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                ctx.memory_access.write_buffer(dst_resource, 0, &buf)?;
                // The read already produced a complete owned shadow. Keep
                // the previous destination allocation for a bound frame.
                std::mem::swap(&mut dst_resource.data, &mut buf);
                // Copy-only operations are never genuine rendered frames.
                dst_resource.draw_count_since_present = 0;
                // A copy into the bound target replaces the target's
                // contents, so the reported frame shows the copied
                // texels and a later draw composes over them.
                if st.target_handle == Some(*dst)
                    && dst_resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                {
                    st.pending_clear = false;
                    let width = dst_resource.desc.width as usize;
                    if width == st.viewport.0 && buf.len() == width * st.viewport.1 * 4 {
                        if buf != dst_resource.data {
                            buf.copy_from_slice(&dst_resource.data);
                        }
                        st.rendered_output = Some((st.viewport, buf));
                    } else {
                        st.capture_target(&dst_resource.data, width);
                    }
                }
            }
            GraphicsCommand::CopyBufferToTextureMip {
                dst,
                dst_mip,
                src,
                src_offset,
                row_pitch,
            } => {
                let dst_res = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_res = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if dst_res.state != ResourceStates::COPY_DEST
                    || src_res.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let format = dst_res
                    .texture_format
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, h) = (dst_res.desc.width as u32, dst_res.desc.height);
                let (lw, lh) = TextureFormat::level_extent(w, h, *dst_mip);
                let min_row_bytes = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::R32Float
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint => lw as usize * 4,
                    TextureFormat::Rgba16Float
                    | TextureFormat::Rg32Float
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lw as usize * 8,
                    TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint => lw as usize * 16,
                    TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint => lw as usize * 2,
                    TextureFormat::R8Unorm
                    | TextureFormat::A8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint => lw as usize,
                    TextureFormat::Bc1Unorm => lw.div_ceil(4) as usize * 8,
                    TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm => {
                        lw.div_ceil(4) as usize * 16
                    }
                };
                let row_count = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R8Unorm
                    | TextureFormat::A8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::Rgba16Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint
                    | TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint
                    | TextureFormat::Rg32Float
                    | TextureFormat::R32Float
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lh as usize,
                    TextureFormat::Bc1Unorm => lh.div_ceil(4) as usize,
                    TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm => {
                        lh.div_ceil(4) as usize
                    }
                };
                let row_pitch = *row_pitch as usize;
                if row_pitch < min_row_bytes || row_count == 0 {
                    return Err(GraphicsError::CopyOutOfRange);
                }
                let dst_off = format.level_offset(w, h, *dst_mip);
                let dst_end = dst_off
                    .checked_add(min_row_bytes * row_count)
                    .filter(|&end| end <= dst_res.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                let src_base =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let mut staged = Vec::with_capacity(min_row_bytes * row_count);
                for row in 0..row_count {
                    let off = src_base
                        .checked_add(row * row_pitch)
                        .ok_or(GraphicsError::CopyOutOfRange)?;
                    let mut line = vec![0u8; min_row_bytes];
                    Self::read_resource(src_res, memory, off, &mut line)?;
                    staged.extend_from_slice(&line);
                }
                let dst_res = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if let Some(&swizzle) = self.swizzle_modes.get(dst) {
                    if *dst_mip != 0
                        || !matches!(
                            format,
                            TextureFormat::Rgba8Unorm
                                | TextureFormat::R8Unorm
                                | TextureFormat::A8Unorm
                        )
                        || dst_res.desc.mip_levels != 1
                        || dst_res.desc.depth_or_array_size != 1
                        || dst_res.guest_backing_addr.is_some()
                    {
                        return Err(GraphicsError::Unsupported("tiled upload subresource"));
                    }
                    let tiled = xenora_texture::tile_from_linear(
                        &staged,
                        xenora_texture::TiledSurfaceDesc {
                            width: lw as usize,
                            height: lh as usize,
                            element: if matches!(
                                format,
                                TextureFormat::R8Unorm | TextureFormat::A8Unorm
                            ) {
                                xenora_texture::ElementLayout::from_bytes(1)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?
                            } else {
                                xenora_texture::ElementLayout::Bpp4
                            },
                            swizzle,
                            pipe_bank_xor: 0,
                        },
                    )
                    .map_err(|_| GraphicsError::Unsupported("tiled texture upload"))?;
                    if tiled.len() != dst_res.data.len() {
                        return Err(GraphicsError::CopyOutOfRange);
                    }
                    dst_res.data.copy_from_slice(&tiled);
                } else {
                    dst_res.data[dst_off..dst_end].copy_from_slice(&staged);
                }
            }
            GraphicsCommand::DrawAbiGeometry {
                pipeline,
                vertex_buffers,
                constant_buffers,
                vertex_count,
            } => {
                let entry = ctx
                    .rdna2_pipelines_snapshot
                    .get(pipeline)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let abi = entry
                    .abi
                    .as_ref()
                    .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
                let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                    "pipeline has no compiled program",
                ))?;
                let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                    GraphicsError::BackendError(
                        "no explicit-ABI geometry renderer is configured".to_string(),
                    )
                })?;
                let initial_pixels = if !st.pending_clear {
                    st.rendered_output
                        .as_ref()
                        .filter(|(v, _)| *v == st.viewport)
                        .map(|(_, frame)| frame.as_slice())
                } else {
                    None
                };
                let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                let pixels = renderer(&AbiGeometryDraw {
                    msl: &compiled.msl,
                    abi,
                    prepared: compiled.prepared.as_ref(),
                    vertex_buffers,
                    constant_buffers,
                    vertex_count: *vertex_count,
                    instance_count: 1,
                    viewport: st.viewport,
                    clear_color: st.clear_color,
                    initial_pixels,
                    texture: sampled.as_ref().map(
                        |(fmt, w, h, bytes, hash, _, mip_levels, mip_level)| TextureView {
                            format: *fmt,
                            width: *w,
                            height: *h,
                            bytes,
                            mip_levels: *mip_levels,
                            mip_level: *mip_level,
                            content_hash: *hash,
                        },
                    ),
                    sampler: sampled.as_ref().map(|(_, _, _, _, _, s, _, _)| *s),
                })?;
                st.draw_count += 1;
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
            }
            GraphicsCommand::SetDescriptorHeaps { .. }
            | GraphicsCommand::SetGraphicsRootSignature { .. }
            | GraphicsCommand::SetGraphicsRootDescriptorTable { .. }
            | GraphicsCommand::SetGraphicsRoot32BitConstants { .. } => {
                self.apply_root_binding(ctx, st, cmd, &mut TableValidation::default())?;
            }
            GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            } => {
                // Includes expanded indirect commands. Submission here means
                // executor entry; validation and native execution still follow.
                static FIRST_SUBMITTED: std::sync::Once = std::sync::Once::new();
                FIRST_SUBMITTED.call_once(|| {
                    eprintln!(
                        "[PHOENIX-INDEXED] submitted list={list:?} command={command_index} indices={index_count_per_instance} instances={instance_count} first={start_index_location} base={base_vertex_location} first_instance={start_instance_location} pipeline={:?} topology={:?} target={:?}",
                        st.active_rdna2_pipeline, st.primitive_topology, st.target_handle
                    );
                });
                let pipeline_entry = resolve_active_pipeline_entry(
                    st.active_rdna2_pipeline,
                    &ctx.rdna2_pipelines_snapshot,
                );
                if let Some(entry) = pipeline_entry.filter(|e| e.phoenix_v44.is_some()) {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    // Triangle strips pass their raw index count to
                    // staging, which expands it; lists keep the
                    // complete-triangle truncation.
                    let count = if st.primitive_topology == 5 {
                        *index_count_per_instance
                    } else {
                        *index_count_per_instance / 3 * 3
                    };
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            entry,
                            m,
                            ctx.device,
                            count,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            entry,
                            m,
                            ctx.device,
                            count,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !pipeline_entry.is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    static FIRST_MRT_DROP: std::sync::Once = std::sync::Once::new();
                    FIRST_MRT_DROP.call_once(|| {
                        eprintln!("[PHOENIX-INDEXED] dropped list={list:?} command={command_index} reason=mrt-no-native-pipeline pipeline={:?}", st.active_rdna2_pipeline);
                    });
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !pipeline_entry.is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    static FIRST_UNTRANSLATED: std::sync::Once = std::sync::Once::new();
                    FIRST_UNTRANSLATED.call_once(|| {
                        eprintln!("[PHOENIX-INDEXED] dropped list={list:?} command={command_index} reason=depth-or-msaa-untranslated pipeline={:?}", st.active_rdna2_pipeline);
                    });
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                // Non-V44 executors below draw triangle lists only. A
                // longer strip reaching them must fail loudly instead
                // of being recorded with the wrong triangle order; a
                // null-instance or <3-index draw still draws nothing,
                // and a 3-index strip is the one list triangle.
                if st.primitive_topology == 5
                    && *instance_count != 0
                    && *index_count_per_instance > 3
                {
                    return Err(GraphicsError::Unsupported(
                        "triangle-strip indexed draws are not expanded outside V44",
                    ));
                }
                if let Some(entry) = pipeline_entry.filter(|p| p.phoenix_v36_graphics.is_some())
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *index_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded index count"));
                    }
                    let (handle, offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let res = self
                        .resources
                        .get(&handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if res.device != ctx.device
                        || res.desc.dimension != ResourceDimension::Buffer
                        || st.target_handle == Some(handle)
                        || (res.state.0 != 0
                            && (res.state.0 & !READ_STATES != 0
                                || res.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let mut indices = Vec::with_capacity(count as usize);
                    for tri in 0..count / 3 {
                        let first = start_index_location
                            .checked_add(tri * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        for v in Self::resolve_triangle_indices(
                            memory,
                            (res, offset, format),
                            (first, *base_vertex_location),
                        )? {
                            indices.push(
                                u32::try_from(v).map_err(|_| GraphicsError::IndexOutOfRange)?,
                            );
                        }
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        entry,
                        memory,
                        ctx.device,
                        count,
                        0,
                        Some(&indices),
                    )?;
                    return Ok(true);
                }

                if *instance_count > 1 || *start_instance_location != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                // A triangle list: every complete group of three indices
                // from the start index is one triangle, drawn in order,
                // and a trailing partial triangle is discarded. Fewer
                // than three indices, or no instance, draws nothing.
                if *index_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = pipeline_entry.filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary indexed draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let (index_handle, index_offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.target_handle == Some(vertex_handle)
                        || st.target_handle == Some(index_handle)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if index_resource.device != device
                        || vertex_res.device != device
                        || self.queues[&queue].device != device
                    {
                        return Err(GraphicsError::Unsupported(
                            "indexed input belongs to another device",
                        ));
                    }
                    let triangle_count = *index_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let mut gathered = vec![0u8; draw_vertices as usize * st.vertex_stride];
                    let mut remaining = gathered.as_mut_slice();
                    for triangle in 0..triangle_count {
                        let first = start_index_location
                            .checked_add(triangle * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        let indices = Self::resolve_triangle_indices(
                            memory,
                            (index_resource, index_offset, format),
                            (first, *base_vertex_location),
                        )?;
                        for idx in indices {
                            let v_off = idx
                                .checked_mul(st.vertex_stride)
                                .and_then(|b| b.checked_add(st.vertex_offset))
                                .ok_or(GraphicsError::IndexOutOfRange)?;
                            let (vertex, rest) = remaining.split_at_mut(st.vertex_stride);
                            Self::read_resource(vertex_res, memory, v_off, vertex)?;
                            remaining = rest;
                        }
                    }
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: gathered,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled.as_ref().map(
                            |(fmt, w, h, bytes, hash, _, mip_levels, mip_level)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                mip_levels: *mip_levels,
                                mip_level: *mip_level,
                                content_hash: *hash,
                            },
                        ),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s, _, _)| *s),
                    })?;
                    st.draw_count += 1;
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
                    return Ok(true);
                }
                let (index_handle, index_offset, format) = st
                    .index_buffer
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let index_resource = self
                    .resources
                    .get(&index_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_res = self
                    .resources
                    .get(&vertex_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let textured = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .map(|(_, signature)| signature)
                    .filter(|signature| signature.srv.is_some() && signature.sampler.is_some());
                let min_stride = if textured.is_some() { 32 } else { 16 };
                if st.vertex_stride < min_stride
                    || st.target_handle == Some(vertex_handle)
                    || st.target_handle == Some(index_handle)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let device = ctx.device;
                if index_resource.device != device
                    || vertex_res.device != device
                    || self.queues[&queue].device != device
                {
                    return Err(GraphicsError::Unsupported(
                        "indexed input belongs to another device",
                    ));
                }
                if let Some(signature) = textured {
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        signature,
                        device,
                        st.target_handle,
                    )?;
                }
                let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                let triangle_count = *index_count_per_instance / 3;
                let index_range = |triangle: u32| {
                    start_index_location
                        .checked_add(triangle * 3)
                        .map(|first| (first, *base_vertex_location))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let (last_start, _) = index_range(triangle_count - 1)?;
                let end = (last_start as usize)
                    .checked_mul(format.size())
                    .and_then(|bytes| bytes.checked_add(index_offset))
                    .and_then(|bytes| bytes.checked_add(3 * format.size()))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > index_resource.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }

                // Preflight all complete indices and vertex records before
                // drawing, without allocating one entry per triangle. The
                // bound target cannot alias any source used by this draw.
                for triangle in 0..triangle_count {
                    let range = index_range(triangle)?;
                    let view = (index_resource, index_offset, format);
                    if textured.is_some() {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices,
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    } else {
                        let positions =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        if positions.iter().flatten().any(|value| !value.is_finite()) {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                st.draw_count += 1;
                for triangle in 0..triangle_count {
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let view = (index_resource, index_offset, format);
                    let range = index_range(triangle)?;
                    let (pixels, coverage) = if let Some(root_signature) = textured {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        let custom_msl = pipeline_entry
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices,
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?
                    } else {
                        let vertices =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                        let custom_msl = pipeline_entry
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let mut pixels = if let Some((msl, r)) = custom_msl {
                            r(&Rdna2Draw {
                                msl,
                                positions: vertices,
                                texcoords: None,
                                viewport: st.viewport,
                                clear_color: st.clear_color,
                                texture: None,
                                sampler: None,
                            })?
                        } else if let Some(renderer) = ctx.backend_renderer {
                            renderer(&vertices, st.viewport, st.clear_color)?
                        } else if backend_id == GraphicsBackendId::MetalNative {
                            return Err(GraphicsError::NativeMetalRequired);
                        } else {
                            Self::execute_software_reference_draw(
                                &vertices,
                                st.viewport,
                                st.clear_color,
                            )?
                        };
                        if let Some(tint) = st.bindings.root_constant_tint() {
                            for (i, covered) in coverage.iter().enumerate() {
                                if *covered {
                                    let off = i * 4;
                                    pixels[off..off + 4].copy_from_slice(&tint);
                                }
                            }
                        }
                        (pixels, coverage)
                    };
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            GraphicsCommand::DrawInstanced {
                vertex_count_per_instance,
                instance_count,
                start_vertex_location,
                start_instance_location,
            } => {
                let pipeline_entry = resolve_active_pipeline_entry(
                    st.active_rdna2_pipeline,
                    &ctx.rdna2_pipelines_snapshot,
                );
                if let Some(entry) = pipeline_entry.filter(|e| e.phoenix_v44.is_some()) {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    // Triangle strips pass their raw vertex count to
                    // staging, which expands it; lists keep the
                    // complete-triangle truncation.
                    let count = if st.primitive_topology == 5 {
                        *vertex_count_per_instance
                    } else {
                        *vertex_count_per_instance / 3 * 3
                    };
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            entry,
                            m,
                            ctx.device,
                            count,
                            *start_vertex_location,
                            None,
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            entry,
                            m,
                            ctx.device,
                            count,
                            *start_vertex_location,
                            None,
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !pipeline_entry.is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !pipeline_entry.is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                // Non-V44 executors below draw triangle lists only. A
                // longer strip reaching them must fail loudly instead
                // of being recorded with the wrong triangle order; a
                // null-instance or <3-vertex draw still draws nothing,
                // and a 3-vertex strip is the one list triangle.
                if st.primitive_topology == 5
                    && *instance_count != 0
                    && *vertex_count_per_instance > 3
                {
                    return Err(GraphicsError::Unsupported(
                        "triangle-strip draws are not expanded outside V44",
                    ));
                }
                if let Some(entry) = pipeline_entry.filter(|p| p.phoenix_v36_graphics.is_some())
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *vertex_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded vertex count"));
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        entry,
                        memory,
                        ctx.device,
                        count,
                        *start_vertex_location,
                        None,
                    )?;
                    return Ok(true);
                }

                if let Some((_, root_signature)) =
                    st.bindings
                        .root_signature
                        .as_ref()
                        .filter(|(_, signature)| {
                            signature.srv.is_some()
                                && signature.sampler.is_some()
                                && !pipeline_entry
                                    .is_some_and(|e| e.phoenix_v27_roots.is_some())
                        })
                {
                    // A textured triangle list: every complete triangle
                    // from the start vertex is drawn in order, and a
                    // trailing partial triangle is discarded. Fewer than
                    // three vertices, or no instance, draws nothing.
                    if *vertex_count_per_instance < 3 || *instance_count == 0 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported(
                            "textured draw other than one instance",
                        ));
                    }
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.vertex_stride < 32 || st.target_handle == Some(vertex_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if vertex_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "textured vertex buffer belongs to another device",
                        ));
                    }
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        root_signature,
                        device,
                        st.target_handle,
                    )?;
                    let triangle_count = *vertex_count_per_instance / 3;
                    let first = u64::from(*start_vertex_location);
                    let last = first + u64::from(triangle_count) * 3 - 1;
                    let end = usize::try_from(last)
                        .ok()
                        .and_then(|index| index.checked_mul(st.vertex_stride))
                        .and_then(|bytes| bytes.checked_add(st.vertex_offset))
                        .and_then(|bytes| bytes.checked_add(32))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    if end > vertex_res.data.len() {
                        return Err(GraphicsError::IndexOutOfRange);
                    }
                    let indices_for = |triangle: u32| {
                        let first = first + u64::from(triangle) * 3;
                        [first as usize, (first + 1) as usize, (first + 2) as usize]
                    };
                    let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                    // Check every complete vertex before the first backend call.
                    for triangle in 0..triangle_count {
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices_for(triangle),
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    }
                    st.draw_count += 1;
                    for triangle in 0..triangle_count {
                        let custom_msl = pipeline_entry
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let (pixels, coverage) = self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices_for(triangle),
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?;
                        Self::phoenix_v36_commit_draw(
                            &mut self.resources,
                            st.viewport,
                            st.scissor,
                            st.clear_color,
                            st.target_handle,
                            &mut st.rendered_output,
                            &mut st.pending_clear,
                            &pixels,
                            &coverage,
                        )?;
                    }
                    return Ok(true);
                }
                // Zero instances, or fewer vertices than one triangle,
                // draw nothing. The flat path draws a triangle list: it
                // starts at the start vertex, reads every vertex with the
                // bound view's stride and draws each complete triangle
                // once, in order. A trailing partial triangle is
                // discarded.
                if *vertex_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = pipeline_entry.filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if st.target_handle == Some(v_res_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if v_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "vertex buffer belongs to another device",
                        ));
                    }
                    let triangle_count = *vertex_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let start_off = usize::try_from(*start_vertex_location)
                        .ok()
                        .and_then(|idx| idx.checked_mul(st.vertex_stride))
                        .and_then(|b| b.checked_add(st.vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let byte_len = (draw_vertices as usize)
                        .checked_mul(st.vertex_stride)
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let mut vertex_bytes = vec![0u8; byte_len];
                    Self::read_resource(v_res, memory, start_off, &mut vertex_bytes)?;
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: vertex_bytes,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled.as_ref().map(
                            |(fmt, w, h, bytes, hash, _, mip_levels, mip_level)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                mip_levels: *mip_levels,
                                mip_level: *mip_level,
                                content_hash: *hash,
                            },
                        ),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s, _, _)| *s),
                    })?;
                    st.draw_count += 1;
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
                    return Ok(true);
                }
                // The bounded flat pipeline has no per-instance inputs or
                // instance-dependent shader behavior. Its opaque writes
                // compose identically for every positive count, so render
                // the list once regardless of the count or start instance.
                st.draw_count += 1;
                let v_res_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                // A target write must not change the preflighted vertices.
                if st.target_handle == Some(v_res_handle) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let v_res = self
                    .resources
                    .get(&v_res_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if v_res.device != ctx.device || v_res.device != self.queues[&queue].device {
                    return Err(GraphicsError::Unsupported(
                        "vertex buffer belongs to another device",
                    ));
                }
                if st.vertex_stride < 16 {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let custom_msl = pipeline_entry
                    .and_then(|p| p.compiled.as_ref())
                    .filter(|_| ctx.rdna2_backend.is_some())
                    .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                // The native backend needs its renderer. Without one the
                // draw cannot run at all, so that error is reported
                // before the vertices are read.
                if ctx.backend_renderer.is_none()
                    && custom_msl.is_none()
                    && backend_id == GraphicsBackendId::MetalNative
                {
                    return Err(GraphicsError::NativeMetalRequired);
                }

                // Validate the entire complete-vertex range before changing the target.
                let triangle_count = *vertex_count_per_instance / 3;
                // Copy the bound strides into locals: the closure below
                // must not hold a borrow of the list state across a commit.
                let vertex_stride = st.vertex_stride;
                let vertex_offset = st.vertex_offset;
                let vertex_address = |index: u64| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| index.checked_mul(vertex_stride))
                        .and_then(|bytes| bytes.checked_add(vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let first = u64::from(*start_vertex_location);
                let last = first + u64::from(triangle_count) * 3 - 1;
                let end = vertex_address(last)?
                    .checked_add(16)
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > v_res.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                // Reject unreadable or non-finite positions before any triangle renders.
                let mut raw = [0u8; 16];
                for index in first..=last {
                    Self::read_resource(v_res, memory, vertex_address(index)?, &mut raw)?;
                    if raw
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|bytes| !f32::from_le_bytes(*bytes).is_finite())
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                }

                for triangle in 0..triangle_count {
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    // Three float4 positions, one vertex per stride step
                    // from the start vertex, inside the resource whether
                    // it is backed by guest memory or by its own bytes.
                    let mut vertices = [[0.0f32; 4]; 3];
                    for (corner, row) in vertices.iter_mut().enumerate() {
                        let index = first + u64::from(triangle) * 3 + corner as u64;
                        let at = vertex_address(index)?;
                        let mut raw = [0u8; 16];
                        Self::read_resource(v_res, memory, at, &mut raw)?;
                        for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                            *value = f32::from_le_bytes(*bytes);
                        }
                    }

                    let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                    let mut pixels = if let Some((msl, r)) = custom_msl {
                        r(&Rdna2Draw {
                            msl,
                            positions: vertices,
                            texcoords: None,
                            viewport: st.viewport,
                            clear_color: st.clear_color,
                            texture: None,
                            sampler: None,
                        })?
                    } else if let Some(renderer) = ctx.backend_renderer {
                        renderer(&vertices, st.viewport, st.clear_color)?
                    } else {
                        Self::execute_software_reference_draw(
                            &vertices,
                            st.viewport,
                            st.clear_color,
                        )?
                    };
                    if let Some(tint) = st.bindings.root_constant_tint() {
                        for (i, covered) in coverage.iter().enumerate() {
                            if *covered {
                                let off = i * 4;
                                pixels[off..off + 4].copy_from_slice(&tint);
                            }
                        }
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
                        &coverage,
                    )?;
                }
            }
            // The `Copy`-payload state-bind and barrier variants are
            // applied by `phoenix_v36_apply_command_at` and never reach
            // this clone path; every other variant is matched above.
            _ => {
                return Err(GraphicsError::Unsupported(
                    "state-bind command reached clone apply path",
                ));
            }
        }
        Ok(true)
    }
}
