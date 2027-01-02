// Local to one synchronous list or cooperative step. Only shared-borrow
// root bindings can carry a proof forward, and changing the signature
// ends it. Heap and slot are decoded anew, including for guest aliases.
#[derive(Default)]
struct TableValidation {
    last: Option<(u32, u32, usize)>,
    #[cfg(test)]
    scans: usize,
}

impl GraphicsContext {
    /// Apply the command recorded at `command_index` in `list` without
    /// cloning the `GraphicsCommand` for the variants handled here.
    ///
    /// The variants in `CopyPayload` have entirely `Copy` payloads and
    /// arm bodies that, after payload extraction, need no borrow of the
    /// recorded command: statebind assignments to the execution state,
    /// the pipeline-presence check, and the two barrier arms' resource
    /// state checks. The payload is extracted under a shared borrow of
    /// `self.command_lists`, that borrow ends, and the (moved, unchanged)
    /// arm body runs on the owned payload — the same borrow split the
    /// callers' clone bought, without copying the whole command enum.
    /// Root bindings borrow the command directly. Remaining variants
    /// use the owned clone path for mutable access to the context.
    fn phoenix_v36_apply_command_at(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        list: GraphicsHandle,
        command_index: usize,
        validation: &mut TableValidation,
    ) -> Result<bool, GraphicsError> {
        // Cached: a per-command `var_os` locks the process environment and
        // allocates on every command. The census is a launch-time
        // diagnostic toggle, so reading it once per process is equivalent.
        static CMD_CENSUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let cmd_census = *CMD_CENSUS
            .get_or_init(|| std::env::var_os("XENORA_CMD_CENSUS").is_some_and(|v| v == "1"));
        if cmd_census {
            if let Some(cmd0) = self
                .command_lists
                .get(&list)
                .and_then(|l| l.commands.get(command_index))
            {
                eprintln!("[CMD-CENSUS] list={list:?} idx={command_index} cmd={cmd0:?}");
            }
        }
        enum CopyPayload {
            BindingApplied,
            SetProvisionedDxilPipeline {
                id: u32,
            },
            SetRdna2Pipeline {
                pipeline: GraphicsHandle,
            },
            SetProvisionedDxilRoot,
            SetProvisionedDxilTarget {
                target: GraphicsHandle,
            },
            SetProvisionedDxilTopology,
            ResourceBarrier {
                resource: GraphicsHandle,
                before: ResourceStates,
                after: ResourceStates,
            },
            UavBarrier {
                resource: Option<GraphicsHandle>,
            },
            SetRenderTargets {
                additional: [Option<GraphicsHandle>; 7],
                color_target: Option<GraphicsHandle>,
                clear_color: [u8; 4],
            },
            PhoenixV371StencilRef {
                reference: u32,
            },
            PhoenixV372BlendFactor {
                factor: [f32; 4],
            },
            PhoenixV373QuadMask {
                mask: u64,
            },
            PhoenixV374DepthBounds {
                min: f32,
                max: f32,
            },
            PhoenixV368DepthTarget {
                depth: Option<GraphicsHandle>,
            },
            SetViewport {
                width: usize,
                height: usize,
            },
            SetPrimitiveTopology {
                topology: u32,
            },
            SetScissorRect {
                left: i32,
                top: i32,
                right: i32,
                bottom: i32,
            },
            SetVertexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                stride: usize,
            },
            SetIndexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                format: IndexFormat,
            },
            ClearIndexBuffer,
            SetGraphicsRootConstantBufferView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
            SetGraphicsRootShaderResourceView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
            ExecuteIndirect {
                signature: [u32; 3],
                max_count: u32,
                arg_buffer: GraphicsHandle,
                arg_offset: u64,
                count_buffer: Option<(GraphicsHandle, u64)>,
                flags: u32,
                bound_pipeline_snapshot: Option<GraphicsHandle>,
            },
        }
        // One lookup for the length, the payload extraction and — only on
        // a payload miss — the owned clone the tail path below applies:
        // three hash probes of the same list became one per command. The
        // payload is `Copy` data (and the clone is owned), so the borrow
        // ends before the arm bodies run under `&mut self`.
        let (command_count, payload, cloned_command) = {
            let commands = &self.command_lists.get(&list).unwrap().commands;
            let cmd = &commands[command_index];
            let payload = match cmd {
                GraphicsCommand::SetDescriptorHeaps { .. }
                | GraphicsCommand::SetGraphicsRootSignature { .. }
                | GraphicsCommand::SetGraphicsRootDescriptorTable { .. }
                | GraphicsCommand::SetGraphicsRoot32BitConstants { .. } => {
                    self.apply_root_binding(ctx, st, cmd, validation)?;
                    Some(CopyPayload::BindingApplied)
                }
                GraphicsCommand::SetProvisionedDxilPipeline { id } => {
                    Some(CopyPayload::SetProvisionedDxilPipeline { id: *id })
                }
                GraphicsCommand::SetRdna2Pipeline { pipeline } => {
                    Some(CopyPayload::SetRdna2Pipeline {
                        pipeline: *pipeline,
                    })
                }
                GraphicsCommand::SetProvisionedDxilRoot => {
                    Some(CopyPayload::SetProvisionedDxilRoot)
                }
                GraphicsCommand::SetProvisionedDxilTarget { target } => {
                    Some(CopyPayload::SetProvisionedDxilTarget { target: *target })
                }
                GraphicsCommand::SetProvisionedDxilTopology => {
                    Some(CopyPayload::SetProvisionedDxilTopology)
                }
                GraphicsCommand::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => Some(CopyPayload::ResourceBarrier {
                    resource: *resource,
                    before: *before,
                    after: *after,
                }),
                GraphicsCommand::UavBarrier { resource } => Some(CopyPayload::UavBarrier {
                    resource: *resource,
                }),
                GraphicsCommand::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => Some(CopyPayload::SetRenderTargets {
                    additional: *additional,
                    color_target: *color_target,
                    clear_color: *clear_color,
                }),
                GraphicsCommand::PhoenixV371StencilRef { reference } => {
                    Some(CopyPayload::PhoenixV371StencilRef {
                        reference: *reference,
                    })
                }
                GraphicsCommand::PhoenixV372BlendFactor { factor } => {
                    Some(CopyPayload::PhoenixV372BlendFactor { factor: *factor })
                }
                GraphicsCommand::PhoenixV373QuadMask { mask } => {
                    Some(CopyPayload::PhoenixV373QuadMask { mask: *mask })
                }
                GraphicsCommand::PhoenixV374DepthBounds { min, max } => {
                    Some(CopyPayload::PhoenixV374DepthBounds {
                        min: *min,
                        max: *max,
                    })
                }
                GraphicsCommand::PhoenixV368DepthTarget { depth } => {
                    Some(CopyPayload::PhoenixV368DepthTarget { depth: *depth })
                }
                GraphicsCommand::SetViewport { width, height } => Some(CopyPayload::SetViewport {
                    width: *width,
                    height: *height,
                }),
                GraphicsCommand::SetPrimitiveTopology { topology } => {
                    Some(CopyPayload::SetPrimitiveTopology { topology: *topology })
                }
                GraphicsCommand::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => Some(CopyPayload::SetScissorRect {
                    left: *left,
                    top: *top,
                    right: *right,
                    bottom: *bottom,
                }),
                GraphicsCommand::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => Some(CopyPayload::SetVertexBuffer {
                    resource: *resource,
                    offset: *offset,
                    stride: *stride,
                }),
                GraphicsCommand::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => Some(CopyPayload::SetIndexBuffer {
                    resource: *resource,
                    offset: *offset,
                    format: *format,
                }),
                GraphicsCommand::ClearIndexBuffer => Some(CopyPayload::ClearIndexBuffer),
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                GraphicsCommand::ExecuteIndirect {
                    signature,
                    max_count,
                    arg_buffer,
                    arg_offset,
                    count_buffer,
                    flags,
                    bound_pipeline_snapshot,
                } => Some(CopyPayload::ExecuteIndirect {
                    signature: *signature,
                    max_count: *max_count,
                    arg_buffer: *arg_buffer,
                    arg_offset: *arg_offset,
                    count_buffer: *count_buffer,
                    flags: *flags,
                    bound_pipeline_snapshot: *bound_pipeline_snapshot,
                }),
                _ => None,
            };
            if !matches!(&payload, Some(CopyPayload::BindingApplied)) {
                validation.last = None;
            }
            let cloned_command = payload.is_none().then(|| cmd.clone());
            (commands.len(), payload, cloned_command)
        };
        if let Some(payload) = payload {
            match payload {
                CopyPayload::BindingApplied => {}
                CopyPayload::SetProvisionedDxilPipeline { id } => {
                    st.dxil_id = Some(id);
                }
                CopyPayload::SetRdna2Pipeline { pipeline } => {
                    if !self.rdna2_pipelines.contains_key(&pipeline) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    st.active_rdna2_pipeline = Some(pipeline);
                }
                CopyPayload::SetProvisionedDxilRoot => {
                    st.dxil_root = true;
                }
                CopyPayload::SetProvisionedDxilTarget { target } => {
                    st.dxil_target = Some(target);
                    st.additional = [None; 7];
                    st.target_handle = Some(target);
                    st.pending_clear = false;
                }
                CopyPayload::SetProvisionedDxilTopology => {
                    st.dxil_triangle = true;
                }
                CopyPayload::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => {
                    if let Some(r) = self.phoenix_v16_msaa.get_mut(&resource) {
                        if r.state != before {
                            // Never abort the list (and its trailing fence
                            // signal) over a shadow-state mismatch: adopt
                            // the guest-asserted after-state, loudly.
                            eprintln!(
                                "[barrier-widen] msaa resource={resource:?} state {:?} != before {before:?}; adopting after {after:?}",
                                r.state
                            );
                        }
                        r.state = after;
                        st.phoenix_v18_attachment_work = true;
                        // Timestamp deferral: an MSAA barrier can be a
                        // list's last command; flush before this exit too.
                        if command_index + 1 == command_count {
                            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
                        }
                        return Ok(true);
                    }
                    match self.resources.get_mut(&resource) {
                        Some(res) => {
                            if res.state != before && before != ResourceStates::COMMON {
                                // Shadow drift: adopt the guest-asserted
                                // after-state and continue — aborting here
                                // strands the list's trailing fence signal.
                                eprintln!(
                                    "[barrier-widen] resource={resource:?} state {:?} != before {before:?}; adopting after {after:?}",
                                    res.state
                                );
                            }
                            res.state = after;
                        }
                        None => {
                            eprintln!(
                                "[barrier-drop] resource={resource:?} not found at execution; transition {before:?}->{after:?} dropped, execution continues"
                            );
                        }
                    }
                }
                CopyPayload::UavBarrier { resource } => {
                    if let Some(handle) = resource
                        && !self.resources.contains_key(&handle)
                    {
                        // Refuse the name, keep the ordering: widen scoped
                        // to global (a no-op check at execution today) and
                        // never abort the list over a barrier refusal.
                        eprintln!(
                            "[uav-barrier-widen] scoped resource={handle:?} not found at execution; widened to global UAV barrier"
                        );
                    }
                }
                CopyPayload::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => {
                    st.additional = additional;
                    st.target_handle = color_target;
                    st.depth_target = None;
                    st.clear_color = clear_color;
                    st.pending_clear = true;
                }
                CopyPayload::PhoenixV371StencilRef { reference } => {
                    st.stencil_reference = reference;
                }
                CopyPayload::PhoenixV372BlendFactor { factor } => {
                    st.blend_factor = factor;
                }
                CopyPayload::PhoenixV373QuadMask { mask } => {
                    st.quad_mask = mask;
                }
                CopyPayload::PhoenixV374DepthBounds { min, max } => {
                    st.depth_bounds = (min, max);
                }
                CopyPayload::PhoenixV368DepthTarget { depth } => {
                    st.depth_target = depth;
                    st.pending_clear = false;
                    if let Some(n) = submit_sync_log_sample(&DSV_BIND_LOG_COUNT) {
                        eprintln!("[PHOENIX-V36.8-DSV-BIND] count={n} {depth:?}");
                    }
                }
                CopyPayload::SetViewport { width, height } => {
                    st.viewport = (width, height);
                }
                CopyPayload::SetPrimitiveTopology { topology } => {
                    st.primitive_topology = topology;
                }
                CopyPayload::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => {
                    st.scissor = Some((left, top, right, bottom));
                }
                CopyPayload::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => {
                    st.vertex_resource = Some(resource);
                    st.vertex_offset = offset;
                    st.vertex_stride = stride;
                }
                CopyPayload::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => st.index_buffer = Some((resource, offset, format)),
                CopyPayload::ClearIndexBuffer => st.index_buffer = None,
                CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 2, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_cbvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
                CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 3, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_srvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
                CopyPayload::ExecuteIndirect {
                    signature,
                    max_count,
                    arg_buffer,
                    arg_offset,
                    count_buffer,
                    flags,
                    bound_pipeline_snapshot,
                } => {
                    self.phoenix_v36_apply_execute_indirect(
                        ctx,
                        st,
                        signature,
                        max_count,
                        arg_buffer,
                        arg_offset,
                        count_buffer,
                        flags,
                        bound_pipeline_snapshot,
                        command_index,
                    )?;
                }
            }
            // Timestamp deferral: a state-bind can be the last command
            // after a deferred timestamp; flush on completion here.
            if command_index + 1 == command_count {
                self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
            }
            return Ok(true);
        }
        let cmd = cloned_command.expect("payload miss clones under the single lookup above");
        let applied = self.phoenix_v36_apply_command(ctx, st, &cmd, command_index)?;
        // Timestamp deferral: only a fully applied last command completes
        // the flight; an unmet wait (`applied == false`) never flushes.
        if applied && command_index + 1 == command_count {
            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
        }
        Ok(applied)
    }

    /// Store every `PhoenixV33bTimestamp` recorded in `list`, in recorded
    /// order, sampling the 100 MHz virtual clock at store time.
    ///
    /// Called exactly when the list's last command has applied, which is
    /// immediately before both callers retire the submission
    /// (`phoenix_v36_finish_list`: counters, presentation, in-flight
    /// removal) with no guest-visible point in between. The pending set
    /// is derived from the recording itself: the cooperative cursor
    /// advances monotonically and never replays a completed command, so
    /// by the last command every timestamp has applied exactly once and
    /// none is stored twice. A list that suspends or fails before its
    /// last command stores nothing. This mirrors larp's `defer_write` /
    /// `Late::Write` landing only after the flight has run.
    fn phoenix_v36_flush_pending_timestamps(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let Some(recorded) = self.command_lists.get(&list) else {
            return Ok(());
        };
        // Store in place rather than staging every address in a fresh
        // Vec: `recorded` borrows `command_lists` while the store mutates
        // the disjoint `resources` field. The pre-scan keeps the
        // live-memory demand (and its error) conditional on a timestamp
        // actually being recorded, exactly as the staging version did.
        if !recorded
            .commands
            .iter()
            .any(|command| matches!(command, GraphicsCommand::PhoenixV33bTimestamp { .. }))
        {
            return Ok(());
        }
        let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
            return Err(GraphicsError::Unsupported(
                "V33B timestamp requires live memory",
            ));
        };
        for command in &recorded.commands {
            if let GraphicsCommand::PhoenixV33bTimestamp { address, width } = command {
                Self::phoenix_v33_store(
                    &mut self.resources,
                    m,
                    *address,
                    *width,
                    Self::guest_timestamp(*width),
                )?;
            }
        }
        Ok(())
    }

    /// Whether every used root parameter in `bindings` holds the kind
    /// of view its root-signature parameter declares: bound tables
    /// only on `Binding::Table` parameters, root constants only on
    /// `Binding::Constants`, CBVs only on descriptor kind 2 and SRVs
    /// only on descriptor kind 3 (the kind codes the root-bind arms
    /// in `phoenix_v36_apply_command_at` enforce). Any root binding
    /// held without a bound root signature is incompatible. This is
    /// a structural lineage guard for the dispatch bound-check (the
    /// the console-dispatch-bound lesson: a wrong-kind
    /// view must never let a dispatch vanish silently); descriptor
    /// *contents* inside bound tables are not re-resolved here — the
    /// bind-time liveness check (`check_table_descriptors_live`)
    /// still owns that, and no compute executor resolves dispatch
    /// roots yet.
    fn dispatch_root_kinds_compatible(bindings: &TableBindings) -> bool {
        let parameter = |index: usize| {
            bindings
                .root_signature
                .as_ref()
                .and_then(|(_, layout)| layout.model.parameters.get(index))
                .map(|parameter| &parameter.binding)
        };
        bindings
            .tables
            .iter()
            .enumerate()
            .all(|(index, table)| {
                table.is_none()
                    || matches!(parameter(index), Some(Binding::Table(_)))
            })
            && bindings
                .root_constants
                .keys()
                .all(|&index| matches!(parameter(index), Some(Binding::Constants { .. })))
            && bindings.root_cbvs.keys().all(|&index| {
                matches!(
                    parameter(index),
                    Some(Binding::Descriptor { kind: 2, .. })
                )
            })
            && bindings.root_srvs.keys().all(|&index| {
                matches!(
                    parameter(index),
                    Some(Binding::Descriptor { kind: 3, .. })
                )
            })
    }

    /// Execution arm for a recorded `GraphicsCommand::ExecuteIndirect`:
    /// fenced readback expansion.
    ///
    /// Fence argument (why reading guest bytes here is safe in this
    /// architecture, and its exact scope): lists execute strictly in
    /// order on this path. The synchronous executor pumps the
    /// cooperative queues, holds the submission while fence waits are
    /// unmet, and applies queue waits (native waits block on the
    /// shared event) before the first command; the cooperative pump
    /// likewise applies waits before its front job and suspends at an
    /// unmet memory wait. Every preceding command in this list has
    /// already applied when this arm runs, so a prior copy into the
    /// argument/count buffer is visible in its shadow and, for
    /// guest-backed buffers, in live guest memory. No async GPU
    /// producer exists in-tree today: compute dispatch is a counted
    /// drop and draws/copies complete synchronously on this path, so
    /// there is no outstanding GPU write to fence against beyond the
    /// queue/memory waits above. Non-goal (named): a future async
    /// compute executor must complete its fence before this read;
    /// GPU-side clamp/indirect encoding is also future work.
    /// Dispatch-arg materialization: for kinds 2/105 the group counts
    /// are snapshotted into owned `[u32; 3]` values after every record
    /// is read and before any expansion applies (below), so no
    /// expanded dispatch re-reads the arg buffer; work-bearing
    /// snapshots are counted in `INDIRECT_DISPATCH_ARGS_MATERIALIZED`.
    /// That snapshot is faithful to the buffer's current bytes only —
    /// args an earlier dropped compute dispatch would have produced
    /// stay pre-dispatch bytes, and their dispatches stay counted
    /// drops in `phoenix_v36_apply_dispatch` (never fabricated work).
    ///
    /// Expansion reuses the existing apply paths verbatim by
    /// recursion: each record becomes `DrawInstanced`,
    /// `DrawIndexedInstanced`, or (kinds 2 and 105) `Dispatch` naming
    /// the snapshot pipeline, applied with this command's index so
    /// draw-constant resolution sees the constants bound before the
    /// indirect call. The snapshot must equal the executing bound
    /// pipeline or the whole call is a loud counted drop, mirroring
    /// `phoenix_v36_apply_dispatch`'s bound check. Kind 10 (mesh) has
    /// no executor here and type 105's flags are unknown: both are
    /// counted drops (flags whenever nonzero, any kind), never
    /// silently reinterpreted. Effective count is
    /// `min(max_count, count_buffer)` when a count buffer is present,
    /// capped at [`EXECUTE_INDIRECT_MAX_EXPANSIONS`] with counted
    /// truncation. All records are read before any expands, so an
    /// unreadable buffer drops the whole call with nothing partial.
    /// Errors from the expanded draws themselves propagate exactly as
    /// direct draws do.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_apply_execute_indirect(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        signature: [u32; 3],
        max_count: u32,
        arg_buffer: GraphicsHandle,
        arg_offset: u64,
        count_buffer: Option<(GraphicsHandle, u64)>,
        flags: u32,
        bound_pipeline_snapshot: Option<GraphicsHandle>,
        command_index: usize,
    ) -> Result<(), GraphicsError> {
        let list = ctx.list;
        let [stride, kind, _node] = signature;
        let record_bytes: usize = match kind {
            0 => 16,
            1 => 20,
            2 | 10 | 105 => 12,
            _ => {
                Self::note_execute_indirect_dropped(
                    list,
                    "unknown-signature-kind",
                    &format!("kind={kind} signature={signature:?}"),
                );
                return Ok(());
            }
        };
        if flags != 0 {
            Self::note_execute_indirect_dropped(
                list,
                "indirect-flags-nonzero",
                &format!("kind={kind} flags={flags:#x}; flags semantics unknown, work not run"),
            );
            return Ok(());
        }
        let Some(pipeline) = bound_pipeline_snapshot else {
            Self::note_execute_indirect_dropped(
                list,
                "no-bound-pipeline-snapshot",
                &format!("kind={kind} max={max_count}"),
            );
            return Ok(());
        };
        if st.active_rdna2_pipeline != Some(pipeline) {
            Self::note_execute_indirect_dropped(
                list,
                "bound-pipeline-mismatch",
                &format!(
                    "kind={kind} snapshot={pipeline:?} active={:?}",
                    st.active_rdna2_pipeline
                ),
            );
            return Ok(());
        }
        if kind == 10 {
            Self::note_execute_indirect_dropped(
                list,
                "dispatch-mesh-no-executor",
                &format!("kind=10 max={max_count}; mesh indirect has no V36 executor"),
            );
            return Ok(());
        }
        if stride < record_bytes as u32 || stride % 4 != 0 {
            Self::note_execute_indirect_dropped(
                list,
                "invalid-stride",
                &format!("kind={kind} stride={stride}"),
            );
            return Ok(());
        }
        if stride > EXECUTE_INDIRECT_MAX_STRIDE {
            Self::note_execute_indirect_dropped(
                list,
                "stride-exceeds-limit",
                &format!(
                    "kind={kind} stride={stride} limit={EXECUTE_INDIRECT_MAX_STRIDE}; nothing expanded"
                ),
            );
            return Ok(());
        }
        // Fenced readback: live guest memory for guest-backed buffers
        // (effective backing), else the shadow prior commands wrote.
        let memory = ctx.memory_access.read();
        let read_u32s = |this: &Self,
                         buffer: GraphicsHandle,
                         offset: u64,
                         words: &mut [u8]|
         -> Result<(), GraphicsError> {
            let res = this
                .resources
                .get(&buffer)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != ctx.device || res.desc.dimension != ResourceDimension::Buffer {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let at = usize::try_from(offset).map_err(|_| GraphicsError::IndexOutOfRange)?;
            Self::read_resource_with_backing(
                res,
                memory,
                at,
                words,
                this.effective_guest_backing_addr(buffer),
            )
        };
        let mut effective = u64::from(max_count);
        if let Some((buffer, offset)) = count_buffer {
            let mut raw = [0u8; 4];
            if let Err(error) = read_u32s(self, buffer, offset, &mut raw) {
                Self::note_execute_indirect_dropped(
                    list,
                    "count-buffer-unreadable",
                    &format!("buffer={buffer:?} offset={offset:#x} error={error:?}"),
                );
                return Ok(());
            }
            effective = effective.min(u64::from(u32::from_le_bytes(raw)));
        }
        let to_expand = effective.min(EXECUTE_INDIRECT_MAX_EXPANSIONS as u64) as usize;
        let truncated = effective.saturating_sub(to_expand as u64);
        if truncated > 0 {
            let kept = EXECUTE_INDIRECT_TRUNCATED.fetch_add(
                truncated,
                std::sync::atomic::Ordering::Relaxed,
            ) + truncated;
            if let Some(n) = submit_sync_log_sample(&EXECUTE_INDIRECT_LOG_COUNT) {
                eprintln!(
                    "[execute-indirect-truncated] count={n} list={list:?} kind={kind} effective={effective} expanded={to_expand} truncated_this_call={truncated} total_truncated={kept} cap={EXECUTE_INDIRECT_MAX_EXPANSIONS}; excess not expanded"
                );
            }
        }
        if to_expand == 0 {
            return Ok(());
        }
        self.remirror_bound_descriptor_tables(&mut st.bindings, memory);
        let stride = stride as usize;
        let mut records: Vec<[u32; 5]> = Vec::with_capacity(to_expand);
        let mut raw = vec![0u8; stride];
        for i in 0..to_expand {
            let at = arg_offset
                .checked_add((i as u64).checked_mul(stride as u64).ok_or(GraphicsError::IndexOutOfRange)?)
                .ok_or(GraphicsError::IndexOutOfRange)?;
            if let Err(error) = read_u32s(self, arg_buffer, at, &mut raw) {
                Self::note_execute_indirect_dropped(
                    list,
                    "arg-buffer-unreadable",
                    &format!("record={i} buffer={arg_buffer:?} offset={at:#x} error={error:?}; nothing expanded"),
                );
                return Ok(());
            }
            let mut words = [0u32; 5];
            for (slot, chunk) in words.iter_mut().zip(raw.chunks_exact(4)) {
                *slot = u32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
            }
            records.push(words);
        }
        // Per-record count caps, checked before any expansion applies:
        // a garbage record must be a loud counted drop, never a dispatch
        // or draw with counts that overflow later size arithmetic. The
        // caps are the native encoder's own (shared through xenora-metal),
        // so indirect work cannot exceed what a direct encode admits.
        for (index, words) in records.iter().enumerate() {
            let counts = match kind {
                0 => ([1, 1, 1], words[1], words[0], 0),
                1 => ([1, 1, 1], words[1], 0, words[0]),
                _ => ([words[0], words[1], words[2]], 0, 0, 0),
            };
            if let Err(error) = xenora_metal::NativeCompute::validate_dispatch_counts(
                counts.0, counts.1, counts.2, counts.3,
            ) {
                Self::note_execute_indirect_dropped(
                    list,
                    "record-counts-exceed-limit",
                    &format!(
                        "record={index} kind={kind} words={words:?} error={error:?}; nothing expanded"
                    ),
                );
                return Ok(());
            }
        }
        // Dispatch-arg materialization (fence argument above): every
        // record is already read, so snapshot kind-2/105 group counts
        // into owned values before any expansion applies. The
        // expansion loop consumes only this snapshot for dispatches —
        // it never re-reads the arg buffer mid-expansion, so a later
        // record cannot observe bytes an earlier expansion changed.
        // Work-bearing snapshots (every axis nonzero) are counted;
        // zero-group snapshots keep the dispatch arm's no-op rule.
        let dispatch_args = materialize_indirect_dispatch_args(kind, &records);
        for groups in &dispatch_args {
            if dispatch_args_ask_for_work(groups) {
                INDIRECT_DISPATCH_ARGS_MATERIALIZED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // Concurrent-run classification for the expansion as one run
        // (see `indirect_dispatch_run_lookahead`): noted once here,
        // because the per-record recursion into the direct dispatch
        // arm sees the `ExecuteIndirect` command at `command_index`
        // and cannot classify the expansion there. Bounded and
        // allocation-free over the already-materialized snapshot;
        // expansion order, barriers outside the call, and the
        // counted-drop execution are unchanged.
        if matches!(kind, 2 | 105) {
            let threshold = concurrent_dispatch_threshold();
            let lookahead = indirect_dispatch_run_lookahead(&dispatch_args, threshold);
            if dispatch_run_encoding(lookahead, threshold) == DispatchRunEncoding::Concurrent {
                note_concurrent_dispatch_run(list, lookahead, threshold);
            }
        }
        for (index, words) in records.iter().enumerate() {
            let expanded = match kind {
                0 => GraphicsCommand::DrawInstanced {
                    vertex_count_per_instance: words[0],
                    instance_count: words[1],
                    start_vertex_location: words[2],
                    start_instance_location: words[3],
                },
                1 => GraphicsCommand::DrawIndexedInstanced {
                    index_count_per_instance: words[0],
                    instance_count: words[1],
                    start_index_location: words[2],
                    base_vertex_location: words[3] as i32,
                    start_instance_location: words[4],
                },
                // Kinds 2 and 105: dispatch arguments from the
                // materialized snapshot only (never a buffer re-read).
                // Type 105 (console DispatchX indirect) is treated as
                // plain group counts; its per-call flags are the
                // recorded `flags` field handled above, never guessed
                // here.
                _ => {
                    let groups = dispatch_args[index];
                    GraphicsCommand::Dispatch {
                        pipeline,
                        group_count_x: groups[0],
                        group_count_y: groups[1],
                        group_count_z: groups[2],
                    }
                }
            };
            self.phoenix_v36_apply_command(ctx, st, &expanded, command_index)?;
            EXECUTE_INDIRECT_EXPANDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(n) = submit_sync_log_sample(&EXECUTE_INDIRECT_LOG_COUNT) {
            eprintln!(
                "[execute-indirect-expanded] count={n} list={list:?} kind={kind} max={max_count} effective={effective} expanded={to_expand} total_expanded={} total_dropped={} total_dispatch_args_materialized={} reason=fenced-readback-expanded",
                EXECUTE_INDIRECT_EXPANDED.load(std::sync::atomic::Ordering::Relaxed),
                EXECUTE_INDIRECT_DROPPED_CALLS.load(std::sync::atomic::Ordering::Relaxed),
                INDIRECT_DISPATCH_ARGS_MATERIALIZED.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        Ok(())
    }

    /// Execution arm for a recorded `GraphicsCommand::Dispatch`.
    ///
    /// There is still no compute executor to run: a compute PSO created
    /// through the service layer is deferred there (a pipeline object
    /// wrapping a null graphics handle, its shader bytes never compiled
    /// into an `Rdna2PipelineEntry`), `Rdna2PipelineEntry.compiled` is a
    /// graphics VS/PS program with no stage field, and the Wave64 kernel
    /// (`crates/shader/src/phoenix_v36_wave.rs`) takes an explicit
    /// register/position/vertex ABI (at most 65,536 invocations, no
    /// UAV/SRV roots, no `SV_GroupID`) — none of that is a guest compute
    /// program. So instead of the wildcard arm's misleading
    /// "state-bind command reached clone apply path" error, a dispatch
    /// here is an explicit *counted drop*: the process counters above
    /// are incremented, one `[compute-dispatch-dropped]` line is logged
    /// with the pipeline, the verbatim group counts and the
    /// `split_compute_dispatch` parts a future executor would run, and
    /// execution continues with the rest of the list (later commands,
    /// timestamps and fence work are not poisoned by an un-runnable
    /// dispatch). This mirrors larp's `State::dispatch`, which counts
    /// and logs every drop (`DROPPED`, `0x… dispatch: dropped, …`)
    /// instead of running the work.
    ///
    /// The pipeline must still exist and belong to the executing device:
    /// unknown or foreign pipelines fail closed exactly as a state-bind
    /// would, and are not counted as drops (that error semantics is
    /// preserved unchanged). A dispatch requesting zero groups in any
    /// dimension asks for no work, so it is a true no-op and is not
    /// counted either.
    ///
    /// Bound-check (before the no-executor drop): the replayed bound
    /// pipeline (`st.active_rdna2_pipeline`) must be this dispatch's
    /// recorded pipeline, and the used root parameters must hold
    /// kind-compatible views
    /// ([`Self::dispatch_root_kinds_compatible`]). A dispatch failing
    /// either check is a counted drop (`unbound-pipeline` /
    /// `root-param-kind-mismatch` in the same sampled log line and
    /// counters), never an execution error and never silent:
    /// submission continues exactly as for the generic drop. This
    /// mirrors the record-time bound check in
    /// `cmd_dispatch_with_bound_pipeline`, which drops (and counts)
    /// a guest dispatch with no bound pipeline before recording.
    ///
    /// Env-gated attempt classification (`XENORA_GUEST_COMPUTE=1`,
    /// default off; [`guest_compute_enabled`]): a bound,
    /// root-compatible dispatch then drops with reason
    /// `guest-compute-env-on-no-executor-missing-abi` (pure precedence
    /// in [`guest_compute_dispatch_drop_reason`]) and the log line
    /// carries `guest_compute_env=true`. It executes nothing — there
    /// is no executor behind the switch yet — so the counted drop is
    /// unchanged; the switch only makes env-on runs self-describing.
    ///
    /// Structured TODO — exact missing guest-compute ABI (verified by
    /// grep at this revision; no item below exists in-tree today):
    /// 1. PSO stage + shader retention: `Rdna2PipelineEntry`
    ///    (`handles.rs`) has no stage field and no compute shader
    ///    bytes; its `compiled` is a graphics VS/PS program, and a
    ///    compute PSO from the service layer is deferred there with a
    ///    null graphics handle. Needed: a compute pipeline entry
    ///    carrying stage, numthreads, shader bytes and its compiled
    ///    compute program.
    /// 2. Root UAV binding: `TableBindings` (`handles.rs`) holds
    ///    `root_cbvs`/`root_srvs`/tables/root constants but no
    ///    `root_uavs`, and no `SetGraphicsRootUnorderedAccessView`
    ///    record/apply arm exists here (only CBV kind 2 and SRV
    ///    kind 3 arms). Needed: record + apply + kind check for root
    ///    UAV parameters, with the UAV descriptor kind code proven
    ///    from the root-signature model in-tree, not assumed.
    /// 3. Guest-program ABI in the shader crate: the Wave64 kernel
    ///    (`phoenix_v36_wave::Abi`/`RuntimeWaveAbi`) takes explicit
    ///    per-invocation VGPR rows, uniform SGPR words and immutable
    ///    region snapshots (at most 65,536 invocations; output is a
    ///    register/position/vertex export). Needed: group/thread IDs
    ///    (`SV_GroupID`/`SV_DispatchThreadID` equivalents), a
    ///    numthreads-to-invocations mapping from item 1, and
    ///    CBV/SRV/UAV root-to-register mapping. No guest-program ABI
    ///    for compute exists in `crates/shader` today.
    /// 4. Metal compute encode + completion (lives in `crates/metal`,
    ///    out of scope for this slice): a compute pipeline state and
    ///    `dispatchThreads` encode for the materialized groups, UAV
    ///    writeback into resource shadow/guest backing, and a
    ///    completion token the CPU-side indirect read in
    ///    `phoenix_v36_apply_execute_indirect` must await before
    ///    materializing args a GPU dispatch produced (its fence
    ///    argument today relies on dispatches being dropped).
    /// Until items 1–4 land, every work-bearing dispatch — direct or
    /// materialized from indirect args — stays a counted drop.
    ///
    /// Builder attribution: this arm cannot tell a guest
    /// `XboxBvhBuilder.dll` builder dispatch from any other dropped
    /// compute dispatch (no provenance is recorded with
    /// `GraphicsCommand::Dispatch`), so it does not increment the
    /// separate `dropped_bvh_builder_*` counters; the log line carries
    /// `bvh_builder_origin=unattributable-at-this-layer` with the
    /// builder counter's current value instead of guessing. See
    /// `DROPPED_BVH_BUILDER_DISPATCHES` for the full audit.
    ///
    /// Contract for the future executor (Apple SDK, `MTLComputeCommandEncoder.h`
    /// / `MTLComputePipeline.h`; recorded here because this arm is where a
    /// dispatch first meets execution, the Metal-side changes themselves
    /// live in `crates/metal`): encode with `dispatchThreads` so grids
    /// that are not multiples of the threadgroup size still run their
    /// tail groups (`dispatchThreadgroups` would need exact multiples
    /// plus bounds guards); choose threadgroup widths that are multiples
    /// of `threadExecutionWidth`, except the exact-64 Wave64 kernels;
    /// assert `staticThreadgroupMemoryLength <= maxThreadgroupMemoryLength`
    /// when a pipeline is prepared (Wave64 kernels allocate roughly
    /// 10–20 KB of static threadgroup memory, `lds_stamp` dominating);
    /// pick the encoder by run length: on a serial encoder a
    /// `memoryBarrierWithScope` between dispatches is a documented
    /// no-op, so barriers only order work on the
    /// concurrent-dispatch/`MTLDispatchTypeConcurrent` design, and
    /// there only for aliasing slots. The run-length decision itself
    /// is implemented here, ahead of that encoder:
    /// `classify_concurrent_dispatch_run` looks ahead from a run's
    /// first work-bearing dispatch over the recorded list (recorded
    /// `ResourceBarrier`/`UavBarrier` commands between dispatches stay
    /// applied in order — classification never removes, inserts or
    /// reorders them; any other command ends the run), counts
    /// work-bearing dispatches capped at the threshold
    /// (`XENORA_CONCURRENT_DISPATCH_THRESHOLD`, default 128), and
    /// notes the run concurrent-eligible once
    /// (`[compute-dispatch-concurrent-run]`, `concurrent_dispatch_run_count`);
    /// an indirect expansion is classified the same way over its
    /// materialized args at its expansion site. Shorter runs are
    /// serial. This changes no execution today — dispatches stay
    /// counted drops until item 4 lands — but when it does, a
    /// concurrent-eligible run must be encoded with the concurrent
    /// dispatch type on one reused encoder, keeping those recorded
    /// barriers, and a serial run on a serial encoder; batch
    /// dispatches into as few command buffers as possible instead of
    /// waiting per dispatch; and set
    /// `MTLComputePipelineDescriptor.maxTotalThreadsPerThreadgroup = 64`
    /// for Wave64 pipelines.
    fn phoenix_v36_apply_dispatch(
        ctx: &PhoenixV36ExecCtx<'_>,
        pipeline: GraphicsHandle,
        group_counts: [u32; 3],
        bound_pipeline: Option<GraphicsHandle>,
        bindings: &TableBindings,
    ) -> Result<(), GraphicsError> {
        let entry = ctx
            .rdna2_pipelines_snapshot
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != ctx.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        let requested_groups = group_counts
            .iter()
            .map(|&n| u128::from(n))
            .product::<u128>();
        if requested_groups == 0 {
            return Ok(());
        }
        let parts = split_compute_dispatch(group_counts[0], group_counts[1], group_counts[2]);
        let runnable_parts = parts
            .iter()
            .filter(|part| part.groups.iter().all(|&n| n != 0))
            .count();
        let root_kinds_ok = Self::dispatch_root_kinds_compatible(bindings);
        // Env-gated attempt classification only: with
        // `XENORA_GUEST_COMPUTE=1` a bound/root-compatible dispatch
        // names the missing executor ABI (see the TODO inventory in
        // this arm's doc comment). Nothing executes either way — the
        // counted drop below is unchanged.
        let guest_compute_env = guest_compute_enabled();
        let reason = guest_compute_dispatch_drop_reason(
            guest_compute_env,
            bound_pipeline == Some(pipeline),
            root_kinds_ok,
            entry.compiled.is_some(),
        );
        let total_dropped =
            DROPPED_COMPUTE_DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let groups_added = u64::try_from(requested_groups).unwrap_or(u64::MAX);
        let _ = DROPPED_COMPUTE_GROUPS.try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| Some(current.saturating_add(groups_added)),
        );
        // Sampled like the other submit_sync diagnostics: the atomic
        // counters above remain the per-dispatch evidence record, and
        // the line prints on the first drop and every 120th thereafter
        // (carrying the running totals) instead of once per dispatch.
        if total_dropped == 1 || total_dropped % 120 == 0 {
            eprintln!(
                "[compute-dispatch-dropped] list={:?} pipeline={pipeline:?} groups={group_counts:?} requested_groups={requested_groups} split_parts={runnable_parts} parts={parts:?} total_dropped={total_dropped} total_groups_dropped={} bound_pipeline={bound_pipeline:?} root_kinds_ok={root_kinds_ok} guest_compute_env={guest_compute_env} reason={reason} bvh_builder_dropped={} bvh_builder_origin=unattributable-at-this-layer; no compute executor exists yet, work not run",
                ctx.list,
                DROPPED_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed),
                // Separate builder counter (see DROPPED_BVH_BUILDER_DISPATCHES):
                // deliberately not incremented by this generic arm.
                DROPPED_BVH_BUILDER_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        Ok(())
    }
}
#[cfg(test)]
mod dispatch_counted_drop_tests {
    use super::*;

    fn dispatch_fixture() -> (GraphicsContext, PhoenixV36ExecCtx<'static>, GraphicsHandle) {
        // The ctx borrows nothing from `g` (snapshot is an Arc, memory is
        // leaked for the fixture's lifetime), so a 'static ctx is sound here.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let memory: &'static GuestMemory = Box::leak(Box::new(GuestMemory::new()));
        let ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        (g, ctx, pipeline)
    }

    #[test]
    fn dispatch_is_counted_drop_not_wildcard_error_and_zero_is_noop() {
        let (mut g, mut ctx, pipeline) = dispatch_fixture();
        let mut st = PhoenixV36ExecState::new();
        let cmd = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 129_600,
            group_count_y: 1,
            group_count_z: 1,
        };
        let before = GraphicsContext::dropped_compute_dispatch_count();
        let groups_before = GraphicsContext::dropped_compute_group_count();
        let builder_before = GraphicsContext::dropped_bvh_builder_dispatch_count();
        let builder_groups_before = GraphicsContext::dropped_bvh_builder_group_count();
        // Applied (Ok(true)): counted + logged, list continues — not the
        // wildcard "state-bind command reached clone apply path" error.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_compute_group_count(),
            groups_before + 129_600
        );
        // A generic counted drop is not builder work: with no builder
        // provenance recorded on the dispatch, the separate BVH-builder
        // counters must not move (see DROPPED_BVH_BUILDER_DISPATCHES).
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_group_count(),
            builder_groups_before
        );

        // Zero groups in any dimension: no work requested, not a drop.
        let empty = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 0,
            group_count_y: 4,
            group_count_z: 1,
        };
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &empty, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );

        // Unknown pipeline: fails closed, and is not counted as a drop.
        let unknown = GraphicsCommand::Dispatch {
            pipeline: GraphicsHandle {
                id: 1 << 30,
                generation: 7,
            },
            group_count_x: 1,
            group_count_y: 1,
            group_count_z: 1,
        };
        assert_eq!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &unknown, 0),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );

        // Bound-check phases (kept in this one test: the dropped
        // counters are process-wide, so a second test asserting exact
        // deltas on them would race this one). The phases above ran
        // with no pipeline bound on the executing state
        // (`active_rdna2_pipeline == None`), i.e. the unbound case:
        // counted drop, not a fault.
        //
        // Bound pipeline matches, but a used root parameter holds a
        // CBV view with no bound root signature to declare it: a
        // kind-incompatible lineage, still a counted drop.
        let bound_cmd = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 2,
            group_count_y: 1,
            group_count_z: 1,
        };
        let mut st = PhoenixV36ExecState::new();
        st.active_rdna2_pipeline = Some(pipeline);
        st.bindings.root_cbvs.insert(0, 0x1000);
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &bound_cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 2
        );

        // Bound pipeline matches and no used root parameters are held:
        // the generic no-compute-executor counted drop.
        let mut st = PhoenixV36ExecState::new();
        st.active_rdna2_pipeline = Some(pipeline);
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &bound_cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 3
        );
    }

    #[test]
    fn indirect_dispatch_args_materialize_as_owned_snapshots() {
        // Pure snapshot semantics (no counters touched, so this
        // cannot race the sole-toucher counter tests above or in
        // `execute_indirect_tests`): kinds 2/105 snapshot the first
        // three words per record; draw kinds snapshot nothing.
        let records = [[2u32, 1, 1, 99, 99], [3, 1, 1, 0, 0], [0, 1, 1, 0, 0]];
        let expected = vec![[2, 1, 1], [3, 1, 1], [0, 1, 1]];
        assert_eq!(materialize_indirect_dispatch_args(2, &records), expected);
        assert_eq!(materialize_indirect_dispatch_args(105, &records), expected);
        assert!(materialize_indirect_dispatch_args(0, &records).is_empty());
        assert!(materialize_indirect_dispatch_args(1, &records).is_empty());
        // Work-bearing = every axis nonzero (the dispatch arm's
        // zero-product no-op rule); the third record asks for none.
        let asked: Vec<bool> = expected.iter().map(|g| dispatch_args_ask_for_work(g)).collect();
        assert_eq!(asked, vec![true, true, false]);
    }

    #[test]
    fn guest_compute_drop_reason_precedence_is_pure() {
        // Bound/root lineage faults outrank the env-on reason; the
        // env-on reason outranks compiled-program state; env-off
        // keeps the historical reasons verbatim.
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, false, false, false),
            "unbound-pipeline"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, false, true),
            "root-param-kind-mismatch"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, true, false),
            "guest-compute-env-on-no-executor-missing-abi"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, true, true),
            "guest-compute-env-on-no-executor-missing-abi"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(false, true, true, false),
            "no-compiled-program"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(false, true, true, true),
            "pipeline-has-no-compute-program"
        );
    }

    #[test]
    fn guest_compute_flag_is_a_stable_singleton_read() {
        assert_eq!(guest_compute_enabled(), guest_compute_enabled());
    }

    /// Threshold parsing: absent/empty/unparseable keep the default
    /// 128; a decimal value (trimmed) wins, including the deliberate
    /// always-concurrent 0. Pure — no env singleton touched.
    #[test]
    fn concurrent_dispatch_threshold_parse_defaults_and_overrides() {
        assert_eq!(parse_concurrent_dispatch_threshold(None), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("abc")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("-1")), 128);
        assert_eq!(
            parse_concurrent_dispatch_threshold(Some("99999999999999999999999999")),
            128
        );
        assert_eq!(parse_concurrent_dispatch_threshold(Some("128")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some(" 64 ")), 64);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("0")), 0);
        assert_eq!(
            DEFAULT_CONCURRENT_DISPATCH_THRESHOLD, 128,
            "pinned default the Wine reference launcher-shaped lookahead uses"
        );
    }

    #[test]
    fn concurrent_dispatch_threshold_is_a_stable_singleton_read() {
        assert_eq!(
            concurrent_dispatch_threshold(),
            concurrent_dispatch_threshold()
        );
    }

    /// The eligibility boundary: at-or-above threshold qualifies, one
    /// below does not, threshold 0 qualifies any work-bearing run,
    /// and a zero lookahead never qualifies.
    #[test]
    fn dispatch_run_encoding_threshold_boundary() {
        assert_eq!(
            dispatch_run_encoding(128, 128),
            DispatchRunEncoding::Concurrent
        );
        assert_eq!(dispatch_run_encoding(127, 128), DispatchRunEncoding::Serial);
        assert_eq!(
            dispatch_run_encoding(129, 128),
            DispatchRunEncoding::Concurrent
        );
        assert_eq!(dispatch_run_encoding(1, 0), DispatchRunEncoding::Concurrent);
        assert_eq!(dispatch_run_encoding(0, 0), DispatchRunEncoding::Serial);
        assert_eq!(dispatch_run_encoding(0, 128), DispatchRunEncoding::Serial);
        assert_eq!(dispatch_run_encoding(1, 1), DispatchRunEncoding::Concurrent);
    }

    fn lookahead_fixture_commands() -> (GraphicsHandle, Vec<GraphicsCommand>) {
        let pipeline = GraphicsHandle {
            id: 7,
            generation: 0,
        };
        let dispatch = |x: u32, y: u32, z: u32| GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: x,
            group_count_y: y,
            group_count_z: z,
        };
        (
            pipeline,
            vec![
                dispatch(1, 1, 1), // 0: work
                GraphicsCommand::UavBarrier { resource: None }, // 1: transparent
                dispatch(0, 1, 1),                               // 2: zero-group, transparent
                GraphicsCommand::ResourceBarrier {
                    resource: pipeline,
                    before: ResourceStates::COMMON,
                    after: ResourceStates::COMMON,
                }, // 3: transparent
                dispatch(2, 1, 1), // 4: work
                GraphicsCommand::SetViewport {
                    width: 1,
                    height: 1,
                }, // 5: run breaker
                dispatch(3, 1, 1), // 6: work, next run
            ],
        )
    }

    /// Forward lookahead: transparent barriers and zero-group
    /// dispatches are skipped (not counted), the first breaker ends
    /// the run, and the count stops at the threshold cap.
    #[test]
    fn dispatch_run_lookahead_skips_transparent_and_stops_at_breaker() {
        let (_pipeline, commands) = lookahead_fixture_commands();
        assert_eq!(dispatch_run_lookahead(&commands, 0, 128), 2);
        assert_eq!(dispatch_run_lookahead(&commands, 4, 128), 1);
        assert_eq!(dispatch_run_lookahead(&commands, 6, 128), 1);
        // A breaker at the start counts nothing; out of range neither.
        assert_eq!(dispatch_run_lookahead(&commands, 5, 128), 0);
        assert_eq!(dispatch_run_lookahead(&commands, 99, 128), 0);
        // Capped at the threshold: two work dispatches exist, cap 1.
        assert_eq!(dispatch_run_lookahead(&commands, 0, 1), 1);
        // Threshold 0 still caps the scan at one dispatch.
        assert_eq!(dispatch_run_lookahead(&commands, 0, 0), 1);
        // Barrier-only tail after one dispatch.
        let (_p, tail) = lookahead_fixture_commands();
        let tail = &tail[..2];
        assert_eq!(dispatch_run_lookahead(tail, 0, 128), 1);
    }

    /// Run-start detection and the combined classification: only the
    /// first work-bearing dispatch of a run classifies, mid-run and
    /// zero-group positions stay serial with no lookahead.
    #[test]
    fn dispatch_run_start_and_classify_only_at_run_start() {
        let (pipeline, commands) = lookahead_fixture_commands();
        assert!(dispatch_run_starts_at(&commands, 0));
        // Index 2 is a zero-group dispatch after a work dispatch and a
        // barrier: mid-run.
        assert!(!dispatch_run_starts_at(&commands, 2));
        // Index 4 directly follows transparent commands back to the
        // work dispatch at 0: mid-run.
        assert!(!dispatch_run_starts_at(&commands, 4));
        // Index 6 follows a breaker: a new run start.
        assert!(dispatch_run_starts_at(&commands, 6));
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 0, 2),
            (DispatchRunEncoding::Concurrent, 2)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 0, 3),
            (DispatchRunEncoding::Serial, 2)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 4, 1),
            (DispatchRunEncoding::Serial, 0),
            "mid-run dispatch never re-classifies the run"
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 2, 1),
            (DispatchRunEncoding::Serial, 0),
            "zero-group dispatch asks for no work"
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 5, 1),
            (DispatchRunEncoding::Serial, 0)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 99, 1),
            (DispatchRunEncoding::Serial, 0)
        );
        // A barrier before any dispatch does not suppress run start.
        let barrier_first = vec![
            GraphicsCommand::UavBarrier { resource: None },
            GraphicsCommand::Dispatch {
                pipeline,
                group_count_x: 1,
                group_count_y: 1,
                group_count_z: 1,
            },
        ];
        assert!(dispatch_run_starts_at(&barrier_first, 1));
        assert_eq!(
            classify_concurrent_dispatch_run(&barrier_first, 1, 1),
            (DispatchRunEncoding::Concurrent, 1)
        );
    }

    /// The default-threshold boundary over a recorded-shape list:
    /// exactly 128 consecutive work dispatches classify concurrent at
    /// the default; 127 stay serial.
    #[test]
    fn concurrent_run_at_default_threshold_boundary() {
        let pipeline = GraphicsHandle {
            id: 8,
            generation: 0,
        };
        let run = |n: usize| -> Vec<GraphicsCommand> {
            (0..n)
                .map(|_| GraphicsCommand::Dispatch {
                    pipeline,
                    group_count_x: 1,
                    group_count_y: 1,
                    group_count_z: 1,
                })
                .collect()
        };
        let at = run(DEFAULT_CONCURRENT_DISPATCH_THRESHOLD);
        assert_eq!(
            classify_concurrent_dispatch_run(&at, 0, DEFAULT_CONCURRENT_DISPATCH_THRESHOLD),
            (DispatchRunEncoding::Concurrent, 128)
        );
        let below = run(DEFAULT_CONCURRENT_DISPATCH_THRESHOLD - 1);
        assert_eq!(
            classify_concurrent_dispatch_run(&below, 0, DEFAULT_CONCURRENT_DISPATCH_THRESHOLD),
            (DispatchRunEncoding::Serial, 127)
        );
        // The scan stops at the cap even when the run continues past it.
        let above = run(200);
        assert_eq!(dispatch_run_lookahead(&above, 0, 128), 128);
    }

    /// Indirect lookahead over materialized args: zero-group records
    /// are transparent, the count caps at the threshold.
    #[test]
    fn indirect_dispatch_run_lookahead_counts_work_bearing_capped() {
        let args = [[1, 1, 1], [2, 2, 2], [0, 0, 0], [3, 3, 3]];
        assert_eq!(indirect_dispatch_run_lookahead(&args, 128), 3);
        assert_eq!(indirect_dispatch_run_lookahead(&args, 2), 2);
        assert_eq!(indirect_dispatch_run_lookahead(&args, 0), 1);
        assert_eq!(indirect_dispatch_run_lookahead(&[], 128), 0);
        assert_eq!(
            dispatch_run_encoding(
                indirect_dispatch_run_lookahead(&args, 3),
                3
            ),
            DispatchRunEncoding::Concurrent
        );
    }

    /// The note helper is the sole toucher of the concurrent-run
    /// counter in the test suite (kept in this one test so the delta
    /// cannot race another note). It moves only that counter.
    #[test]
    fn concurrent_dispatch_run_note_increments_run_counter() {
        let before = GraphicsContext::concurrent_dispatch_run_count();
        note_concurrent_dispatch_run(
            GraphicsHandle {
                id: 9,
                generation: 0,
            },
            128,
            128,
        );
        assert_eq!(GraphicsContext::concurrent_dispatch_run_count(), before + 1);
    }
}

/// Timestamp-deferral region: `PhoenixV33bTimestamp` stores land only
/// when the flight completes (larp `defer_write` / `Late::Write`), never
/// at the timestamp's place in a list that then suspends.
#[cfg(test)]
mod timestamp_deferred_tests {
    use super::*;

    fn fixture() -> (
        GraphicsContext,
        GuestMemory,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10008, &u64::MAX.to_le_bytes()).unwrap();
        (g, m, l, q, a)
    }

    #[test]
    fn timestamp_deferred_until_v36_wait_completes() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        // Suspended at the wait after applying the timestamp command:
        // the cell still holds the sentinel, nothing retired.
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_until_sync_completion_when_last() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.close_command_list(l).unwrap();
        let before = monotonic_nanos() / 10;
        g.phoenix_v27_execute_guest_lists_with(q, &[l], &mut m, false)
            .unwrap();
        let after = monotonic_nanos() / 10;
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_across_step_budget_to_copy_tail() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        // 63 writes fill the first step's 64-command budget with the
        // timestamp; the viewport (a copy-payload state-bind) is last.
        for i in 0..63u64 {
            g.phoenix_v30_record_write(l, &m, 0x10010 + i * 4, 4, 1000 + i)
                .unwrap();
        }
        g.cmd_set_viewport(l, 4, 3).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010 + 62 * 4).unwrap(), 1062);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }
}

#[cfg(test)]
mod execute_indirect_tests {
    use super::*;

    /// Serializes the tests that assert exact deltas of the process-wide
    /// indirect-execution counters: cargo runs the tests of one binary in
    /// parallel, so a sibling test expanding records would race the deltas.
    static COUNTER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const ARG: u64 = 0x10000;
    const COUNT: u64 = 0x30000;

    struct Fx {
        g: GraphicsContext,
        ctx: PhoenixV36ExecCtx<'static>,
        pipeline: GraphicsHandle,
        mem: &'static mut GuestMemory,
    }

    fn fixture() -> Fx {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let buffer_desc = |width: u64| ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        };
        let vb = g
            .create_committed_resource(
                device,
                buffer_desc(256),
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        let verts: [[f32; 4]; 3] = [
            [-0.5, -0.5, 0.0, 1.0],
            [0.5, -0.5, 0.0, 1.0],
            [0.0, 0.5, 0.0, 1.0],
        ];
        let mut vb_data = Vec::new();
        for v in verts {
            for x in v {
                vb_data.extend_from_slice(&x.to_le_bytes());
            }
        }
        g.resources.get_mut(&vb).unwrap().data = vb_data;
        let ib = g
            .create_committed_resource(
                device,
                buffer_desc(256),
                ResourceStates::INDEX_BUFFER,
                None,
            )
            .unwrap();
        g.resources.get_mut(&ib).unwrap().data =
            [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
        let arg = g
            .create_committed_resource(
                device,
                buffer_desc(0x20000),
                ResourceStates::COMMON,
                Some(ARG),
            )
            .unwrap();
        let count = g
            .create_committed_resource(device, buffer_desc(256), ResourceStates::COMMON, Some(COUNT))
            .unwrap();
        let _ = (arg, count);
        let mem: &'static mut GuestMemory = Box::leak(Box::new(GuestMemory::new()));
        mem.map_region(ARG, 0x21000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        // SAFETY (test fixture): `mem` is leaked for the process and
        // never freed; the shared handle only reads it while the
        // owning `Fx` writes between applies (one fixture per test,
        // no concurrent access to its guest memory).
        let mem_ro: &'static GuestMemory = unsafe { &*std::ptr::from_ref(mem) };
        let ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(mem_ro),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        // Stash buffer handles in the list-state factory below via ctx list resources:
        // arg/count/vb/ib are rediscovered by creation order in state().
        Fx { g, ctx, pipeline, mem }
    }

    impl Fx {
        fn buffers(&self) -> (GraphicsHandle, GraphicsHandle, GraphicsHandle, GraphicsHandle) {
            // Resources in creation order: vb, ib, arg, count (device entries filtered).
            let mut vbs: Vec<GraphicsHandle> = self
                .g
                .resources
                .iter()
                .filter(|(_, r)| r.desc.dimension == ResourceDimension::Buffer)
                .map(|(h, _)| *h)
                .collect();
            vbs.sort_by_key(|h| h.id);
            (vbs[0], vbs[1], vbs[2], vbs[3])
        }
        fn state(&self) -> PhoenixV36ExecState {
            let (vb, ib, _, _) = self.buffers();
            let mut st = PhoenixV36ExecState::new();
            st.active_rdna2_pipeline = Some(self.pipeline);
            st.vertex_resource = Some(vb);
            st.vertex_stride = 16;
            st.index_buffer = Some((ib, 0, IndexFormat::R16Uint));
            st
        }
        fn write_words(&mut self, at: u64, words: &[u32]) {
            for (i, w) in words.iter().enumerate() {
                let addr = at + 4 * i as u64;
                let old = self.mem.read_u32(addr).unwrap_or(0);
                let _ = old;
                self.mem.write_u32(addr, *w).unwrap();
            }
        }
        fn apply(&mut self, st: &mut PhoenixV36ExecState, cmd: GraphicsCommand) -> bool {
            self.g
                .phoenix_v36_apply_command(&mut self.ctx, st, &cmd, 0)
                .unwrap()
        }
        fn indirect(
            &self,
            signature: [u32; 3],
            max_count: u32,
            count_buffer: Option<(GraphicsHandle, u64)>,
            flags: u32,
            snapshot: Option<GraphicsHandle>,
        ) -> GraphicsCommand {
            let (_, _, arg, _) = self.buffers();
            GraphicsCommand::ExecuteIndirect {
                signature,
                max_count,
                arg_buffer: arg,
                arg_offset: 0,
                count_buffer,
                flags,
                bound_pipeline_snapshot: snapshot,
            }
        }
    }

    #[test]
    fn indirect_expansion_count_flags_unbound_and_cap() {
        let _counter_guard = COUNTER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Single test for the process-wide indirect counters (exact
        // deltas would race a parallel indirect test).
        let mut fx = fixture();
        let (_, _, _, count) = fx.buffers();
        let expanded0 = GraphicsContext::execute_indirect_expanded_count();
        let dropped0 = GraphicsContext::execute_indirect_dropped_count();
        let truncated0 = GraphicsContext::execute_indirect_truncated_count();
        let mut st = fx.state();

        // Hand-derived: two {3 verts, 1 instance, 0, 0} draw records.
        fx.write_words(ARG, &[3, 1, 0, 0, 3, 1, 0, 0]);
        let cmd = fx.indirect([16, 0, 0], 2, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 2);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 2
        );

        // Count buffer clamps max 10 to the written 1.
        fx.write_words(COUNT, &[1]);
        fx.write_words(ARG, &[3, 1, 0, 0]);
        st.draw_count = 0;
        let cmd = fx.indirect([16, 0, 0], 10, Some((count, 0)), 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 1);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 3
        );

        // Nonzero flags: loud counted drop, nothing drawn.
        st.draw_count = 0;
        let cmd = fx.indirect([16, 0, 0], 1, None, 1, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 1
        );

        // No bound pipeline snapshot: loud counted drop.
        let cmd = fx.indirect([16, 0, 0], 1, None, 0, None);
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 2
        );

        // Cap: 4097 records expand exactly 4096, one counted-truncated.
        let words: Vec<u32> = [3u32, 1, 0, 0].repeat(4097);
        fx.write_words(ARG, &words);
        let cmd = fx.indirect(
            [16, 0, 0],
            4097,
            None,
            0,
            Some(fx.pipeline),
        );
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, EXECUTE_INDIRECT_MAX_EXPANSIONS);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 3 + EXECUTE_INDIRECT_MAX_EXPANSIONS as u64
        );
        assert_eq!(
            GraphicsContext::execute_indirect_truncated_count(),
            truncated0 + 1
        );
    }

    #[test]
    fn indirect_indexed_and_kind_variants() {
        let _counter_guard = COUNTER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = fixture();
        let mut st = fx.state();
        // One indexed record {3 indices, 1 instance, 0, base 0, 0}.
        fx.write_words(ARG, &[3, 1, 0, 0, 0]);
        let cmd = fx.indirect([20, 1, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 1);

        // Type 105 routes to the dispatch arm; zero groups is its no-op.
        st.draw_count = 0;
        fx.write_words(ARG, &[0, 1, 1]);
        let cmd = fx.indirect([12, 105, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);

        // Mesh kind 10: counted drop at execution, nothing drawn.
        fx.write_words(ARG, &[1, 1, 1]);
        let cmd = fx.indirect([12, 10, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);

        // Snapshot/active mismatch: counted drop, nothing drawn.
        let other = fx.pipeline;
        st.active_rdna2_pipeline = None;
        fx.write_words(ARG, &[3, 1, 0, 0]);
        let cmd = fx.indirect([16, 0, 0], 1, None, 0, Some(other));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
    }

    #[test]
    fn indirect_garbage_stride_and_counts_are_counted_drops() {
        let _counter_guard = COUNTER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = fixture();
        let mut st = fx.state();
        let expanded0 = GraphicsContext::execute_indirect_expanded_count();
        let dropped0 = GraphicsContext::execute_indirect_dropped_count();

        // A stride near u32::MAX would allocate ~4 GiB for one record read.
        fx.write_words(ARG, &[3, 1, 0, 0]);
        let cmd = fx.indirect([u32::MAX & !3, 0, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0
        );
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 1
        );

        // [1 << 24, 1, 1] groups exceed the threadgroup cap: the whole call
        // is a counted drop before any record expands.
        fx.write_words(ARG, &[1 << 24, 1, 1]);
        let cmd = fx.indirect([12, 2, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0
        );
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 2
        );
    }
}
