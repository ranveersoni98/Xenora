/// A QueueExecute batch held back because one of its lists was still
/// recording when the title submitted it. The title expects the
/// recording thread to close the list concurrently (real threads on
/// hardware); the cooperative scheduler defers the batch instead and
/// runs it from the next pump once every list has closed, preserving
/// the submitted order.
pub(crate) struct DeferredExecute {
    pub queue: GraphicsHandle,
    pub lists: Vec<GraphicsHandle>,
}

impl GraphicsContext {
    /// Whether any command list is currently in recording state. The
    /// scheduler stall-breaker consults this before waking the
    /// graphics-submitter shape: a fabricated token is only safe once
    /// every list is closed.
    pub(crate) fn any_command_list_recording(&self) -> bool {
        self.command_lists.values().any(|cl| cl.is_recording)
    }

    /// Guest TEB of the thread that last opened (reset) a command list, if
    /// any list is still recording. The scheduler can prefer that thread so
    /// the list closes promptly instead of waiting behind other work.
    pub(crate) fn recording_owner_teb(&self) -> Option<u64> {
        if !self.any_command_list_recording() {
            return None;
        }
        self.recording_owner_teb
    }

    /// Whether `list` is in recording state.
    pub(crate) fn command_list_recording(&self, list: GraphicsHandle) -> bool {
        self.command_lists
            .get(&list)
            .is_some_and(|cl| cl.is_recording)
    }

    /// Whether a batch is already held for `queue`. A queue with held work
    /// must hold every later batch too, or fence signals could execute out
    /// of order (a non-monotonic signal is refused, and the title asserts on
    /// the failure).
    pub(crate) fn has_deferred_execute(&self, queue: GraphicsHandle) -> bool {
        self.deferred_executes
            .iter()
            .any(|deferred| deferred.queue == queue)
    }

    /// Hold `lists` for `queue` until every one of them has closed.
    pub(crate) fn defer_execute(&mut self, queue: GraphicsHandle, lists: Vec<GraphicsHandle>) {
        eprintln!(
            "[deferred-execute] queue={queue:?} lists={lists:?} (a list is still recording)"
        );
        self.deferred_executes.push(DeferredExecute { queue, lists });
    }

    /// Execute every deferred batch whose lists have all closed. Called
    /// from the V36 pump, which owns both the queue and guest memory.
    pub(crate) fn run_deferred_executes(&mut self) -> Result<(), GraphicsError> {
        if self.deferred_executes.is_empty() {
            return Ok(());
        }
        // Strict FIFO per queue: the first held batch of a queue runs only
        // when its lists have closed, and later batches of that queue wait
        // behind it even if their own lists are closed, so the guest's
        // fence signals keep their submitted order.
        let mut waiting = Vec::new();
        let mut held_queues = std::collections::HashSet::new();
        for deferred in std::mem::take(&mut self.deferred_executes) {
            let ready = !held_queues.contains(&deferred.queue)
                && deferred
                    .lists
                    .iter()
                    .all(|&list| self.command_lists.get(&list).is_some_and(|cl| !cl.is_recording));
            if !ready {
                held_queues.insert(deferred.queue);
                waiting.push(deferred);
                continue;
            }
            eprintln!(
                "[deferred-execute] running queue={:?} lists={:?}",
                deferred.queue, deferred.lists
            );
            if let Err(error) = self.phoenix_v36_enqueue(deferred.queue, &deferred.lists) {
                // Drop the batch rather than requeueing forever: the guest
                // already believes the submit succeeded.
                eprintln!(
                    "[deferred-execute] failed queue={:?}: {error:?}",
                    deferred.queue
                );
            }
        }
        self.deferred_executes = waiting;
        Ok(())
    }

    /// Handles of every command list currently in recording state
    /// (diagnostic for the stall-breaker's submitter gate).
    pub(crate) fn recording_command_lists(&self) -> Vec<GraphicsHandle> {
        self.command_lists
            .iter()
            .filter(|(_, cl)| cl.is_recording)
            .map(|(&handle, _)| handle)
            .collect()
    }

    pub(crate) fn note_guest_submission(&mut self, queue: GraphicsHandle, lists: &[GraphicsHandle]) {
        if let Some(q) = self.queues.get_mut(&queue) {
            q.sent_lists.extend(lists.iter().copied());
        }
    }

    pub(crate) fn note_guest_signal(&mut self, queue: GraphicsHandle, success: bool) {
        if let Some(q) = self.queues.get_mut(&queue) {
            if !success && !q.sent_lists.is_empty() {
                eprintln!("[queue-submit] SENT queue={queue:?} lists={} trailing signal failed", q.sent_lists.len());
                q.failed_signal_lists.extend(q.sent_lists.drain());
            } else {
                q.sent_lists.clear();
            }
        }
    }

    fn signal_failed_for(&self, list: GraphicsHandle) -> bool {
        self.queues.values().any(|queue| queue.failed_signal_lists.contains(&list))
    }

    pub(crate) fn phoenix_v27_execute_guest_lists(&mut self,queue:GraphicsHandle,lists:&[GraphicsHandle],memory:&mut GuestMemory)->Result<(),GraphicsError>{
        // PHOENIX_V36_MIXED_QUEUE is opt-in and default off. `cargo test`
        // cannot mutate the process environment safely in parallel, so the
        // routing decision is a parameter of the implementation below and
        // this wrapper only reads the variable.
        // Queue.Wait is a GPU dependency. A live guest must be able to
        // submit the producer later, even when mixed scheduling is off.
        let q = self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if lists.is_empty() { return Ok(()); }
        let ordered = !q.fence_waits.is_empty() || !q.pending_signals.is_empty()
            || !q.phoenix_v33_jobs.is_empty() || !q.phoenix_v36_jobs.is_empty();
        if ordered {
            self.phoenix_v33_pump(memory)?;
            self.phoenix_v36_pump(memory)?;
            self.phoenix_v36_enqueue(queue, lists)?;
            return self.phoenix_v36_pump(memory);
        }
        let mixed = std::env::var_os("XENORA_PHOENIX_V36_MIXED_QUEUE").is_some_and(|v| v == "1");
        self.phoenix_v27_execute_guest_lists_with(queue, lists, memory, mixed)
    }

    /// Execute `lists` on `queue`. When `v36_mixed_queue` is set, full
    /// graphics lists run through the cooperative scheduler with persistent
    /// cursors; memory-only lists keep the V33 fast path. A list containing
    /// any `PhoenixV30WaitValue` always takes that branch, even with the
    /// opt-in off: the synchronous path can only fail an unmet wait, while
    /// the cooperative branch suspends and resumes it at service pumps.
    fn phoenix_v27_execute_guest_lists_with(&mut self,queue:GraphicsHandle,lists:&[GraphicsHandle],memory:&mut GuestMemory,v36_mixed_queue:bool)->Result<(),GraphicsError>{
        // A wait forces cooperative execution only when it isn't already
        // selected. The queue still validates and executes every command.
        if v36_mixed_queue || lists.iter().any(|&list| {
            self.command_lists.get(&list).is_some_and(|cl| {
                cl.commands.iter().any(|cmd| matches!(cmd, GraphicsCommand::PhoenixV30WaitValue { .. }))
            })
        }) {
            self.phoenix_v33_pump(memory)?;
            if !lists.is_empty() && lists.iter().all(|&l|self.phoenix_v33_memory_only(l)) {
                self.phoenix_v33_enqueue(queue,lists)?;
                return self.phoenix_v33_pump(memory);
            }
            // A suspended V33 prefix owns this queue: enqueued V36 work
            // behind it holds (the V36 step returns without progress
            // while V33 jobs remain) and runs in order once it retires,
            // instead of faulting this submission.
            self.phoenix_v36_pump(memory)?;
            self.phoenix_v36_enqueue(queue,lists)?;
            return self.phoenix_v36_pump(memory);
        }
        if std::env::var_os("XENORA_PHOENIX_V33_MEMORY_QUEUE").is_some_and(|v|v=="1") {
            self.phoenix_v33_pump(memory)?;
            if !lists.is_empty() && lists.iter().all(|&l|self.phoenix_v33_memory_only(l)) {
                self.phoenix_v33_enqueue(queue,lists)?;
                return self.phoenix_v33_pump(memory);
            }
            // Non-memory-only lists behind a suspended V33 prefix fall
            // through to the synchronous loop, whose execute path holds
            // them on the cooperative tail in order (see submit_sync).
        }
        if lists.len()>MAX_SUBMISSION_LISTS{return Err(GraphicsError::Unsupported("more than 4096 command lists per submission"));}
        if !self.queues.contains_key(&queue){return Err(GraphicsError::InvalidQueueHandle);}
        // A list may appear twice in one ExecuteCommandLists batch: D3D12
        // executes it once per occurrence in order, and the title submits
        // such batches (live: [list23, list23]) on its front end. The
        // per-occurrence preflight below still validates each execution.
        for &list in lists{self.preflight_command_submission(queue,list)?;}
        let closure=self.backend.clone();let id=self.backend_id;
        let renderer:Option<&BackendRenderer<'_>>=match &closure {
            Some(r)=>{let renderer:&BackendRenderer<'_>=r.as_ref();Some(renderer)},
            None=>None,
        };
        for &list in lists{self.execute_command_list_internal(queue,list,PhoenixV27Memory::Live(&mut *memory),renderer,id)?;}
        Ok(())
    }

    fn parse_xr2s_container(bytes: &[u8], expected_stage: u32) -> Result<&[u8], GraphicsError> {
        if bytes.len() < 20 || &bytes[0..4] != b"XR2S" {
            return Err(GraphicsError::Unsupported("invalid XR2S shader header"));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let stage = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let code_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        if version != 1
            || stage != expected_stage
            || code_len == 0
            || !code_len.is_multiple_of(4)
            || code_len > 1024 * 1024
            || bytes.len() != 16 + code_len
        {
            return Err(GraphicsError::Unsupported("malformed XR2S shader payload"));
        }
        Ok(&bytes[16..])
    }

    pub(crate) fn cmd_set_pipeline_state(
        &mut self,
        list: GraphicsHandle,
        pipeline: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .rdna2_pipelines
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if entry.device != cl.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "graphics pipeline requires direct list",
            ));
        }
        cl.commands
            .push(GraphicsCommand::SetRdna2Pipeline { pipeline });
        Ok(())
    }

    /// Record an explicit-ABI triangle-list draw.
    ///
    /// The pipeline must have been created with
    /// [`Self::create_rdna2_pipeline_from_native`] and belong to the list's
    /// device. Every vertex buffer and constant buffer the ABI declares must be
    /// supplied exactly once, and every stream must cover the bytes the ABI
    /// requires for the vertex count. Nothing is recorded when a check fails.
    #[allow(clippy::too_many_arguments)]
    pub fn record_abi_geometry(
        &mut self,
        list: GraphicsHandle,
        pipeline: GraphicsHandle,
        vertex_buffers: Vec<AbiBufferStream>,
        constant_buffers: Vec<AbiBufferStream>,
        vertex_count: u32,
    ) -> Result<(), GraphicsError> {
        let entry = self
            .rdna2_pipelines
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let abi = entry
            .abi
            .as_ref()
            .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
        if entry.compiled.is_none() {
            return Err(GraphicsError::Unsupported(
                "pipeline has no compiled program",
            ));
        }
        let cl = self
            .command_lists
            .get_mut(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if entry.device != cl.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        if vertex_count == 0 || vertex_count > 65_535 || vertex_count % 3 != 0 {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw expects a nonzero triangle-list vertex count",
            ));
        }
        for buffer in &abi.vertex_buffers {
            let stream = vertex_buffers
                .iter()
                .find(|stream| stream.slot == buffer.slot)
                .ok_or(GraphicsError::Unsupported(
                    "a declared vertex buffer stream is not bound",
                ))?;
            if stream.bytes.len() % 4 != 0 {
                return Err(GraphicsError::Unsupported(
                    "vertex buffer stream is not word aligned",
                ));
            }
            let instances = match buffer.step_rate {
                xenora_shader::InputRate::PerVertex => vertex_count,
                xenora_shader::InputRate::PerInstance => 1,
            };
            let needed = u64::from(buffer.stride) * u64::from(instances);
            if stream.bytes.len() as u64 != needed {
                return Err(GraphicsError::Unsupported(
                    "vertex buffer stream does not match the ABI stride and count",
                ));
            }
        }
        if vertex_buffers.len() != abi.vertex_buffers.len() {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw bound an undeclared vertex buffer",
            ));
        }
        for buffer in &abi.constant_buffers {
            let stream = constant_buffers
                .iter()
                .find(|stream| stream.slot == buffer.slot)
                .ok_or(GraphicsError::Unsupported(
                    "a declared constant buffer stream is not bound",
                ))?;
            if stream.bytes.len() != buffer.size as usize {
                return Err(GraphicsError::Unsupported(
                    "constant buffer stream does not match the ABI size",
                ));
            }
        }
        if constant_buffers.len() != abi.constant_buffers.len() {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw bound an undeclared constant buffer",
            ));
        }
        if !cl.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "explicit-ABI draw requires a direct list",
            ));
        }
        cl.commands.push(GraphicsCommand::DrawAbiGeometry {
            pipeline,
            vertex_buffers,
            constant_buffers,
            vertex_count,
        });
        Ok(())
    }

    pub fn destroy_rdna2_pipeline(
        &mut self,
        pipeline: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if !self.rdna2_pipelines.contains_key(&pipeline) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bound = self.command_lists.values().any(|list| {
            list.commands.iter().any(|cmd| {
                matches!(cmd, GraphicsCommand::SetRdna2Pipeline { pipeline: p } if *p == pipeline)
            })
        });
        if bound {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.rdna2_pipelines.entries.remove(&pipeline);
        self.bump_rdna2_pipelines_version();
        Ok(())
    }

    /// Release loader-held prepared pipeline states at the present
    /// boundary for every pipeline whose draw backend can re-prepare:
    /// explicit-ABI entries (the ABI draw backend rebuilds the
    /// single-RGBA8 descriptor from the retained MSL) and any entry
    /// whose compiled pipeline stored its exact descriptor
    /// (`prepared_desc`, currently the V44/V36 attachment backends,
    /// whose draw closures re-prepare from the stored descriptor).
    /// The compiled MSL/descriptor stay, so re-preparation is a cache
    /// hit while the Metal cache retains the state and a correct
    /// recompile otherwise — never a silent no-op draw. Entries with
    /// neither an ABI nor a stored descriptor keep their prepared
    /// refs: their draw paths cannot reconstruct the descriptor.
    /// Without this, every pipeline ever compiled pins its
    /// `MTLRenderPipelineState` through the loader map for the process
    /// life, defeating the Metal prepared cache's entry cap (tens of
    /// thousands of retained states at title scale). Returns how many
    /// were released.
    pub fn release_abi_pipeline_prepared(&mut self) -> usize {
        let mut released = 0usize;
        self.rdna2_pipelines.prepared_bytes = 0;
        for entry in self.rdna2_pipelines.entries.values_mut() {
            if entry.compiled.as_ref().is_some_and(|c| {
                c.prepared.is_some() && (entry.abi.is_some() || entry.phoenix_v36_graphics.is_some() || c.can_reprepare())
            }) {
                let compiled = Arc::make_mut(entry).compiled.as_mut().expect("checked above");
                Arc::make_mut(compiled).prepared = None;
                released += 1;
            }
        }
        if released > 0 {
            self.rdna2_snapshot_cache = None;
            self.bump_rdna2_pipelines_version();
        }
        released
    }

    /// Retrieve the currently configured backend ID.
    pub fn current_backend_id(&self) -> GraphicsBackendId {
        self.backend_id
    }

    /// Install a trusted host renderer for a finite collection of exact DXIL
    /// pairs. Only resource-free, SV_VertexID triangle fixtures are admitted by
    /// the COM layer. The caller must compile these exact shaders ahead of time.
    pub fn set_provisioned_dxil_renderer<F>(
        &mut self,
        pairs: Vec<(Vec<u8>, Vec<u8>)>,
        render: F,
    ) -> Result<(), GraphicsError>
    where
        F: Fn(u32, (usize, usize), &[u8]) -> Result<Vec<u8>, GraphicsError> + Send + Sync + 'static,
    {
        if self.provisioned_dxil.is_some()
            || !self.command_lists.is_empty()
            || pairs.is_empty()
            || pairs.len() > 8
            || pairs.iter().any(|(v, p)| {
                [v, p]
                    .into_iter()
                    .any(|b| b.len() < 32 || b.len() > 1024 * 1024 || !b.starts_with(b"DXBC"))
            })
        {
            return Err(GraphicsError::Unsupported(
                "provisioned DXIL renderer configuration",
            ));
        }
        self.provisioned_dxil = Some(ProvisionedDxil {
            pairs,
            render: Arc::new(render),
        });
        self.backend_id = GraphicsBackendId::MetalNative;
        Ok(())
    }
    pub(crate) fn provisioned_dxil_id(&self, vs: &[u8], ps: &[u8]) -> Option<u32> {
        self.provisioned_dxil
            .as_ref()?
            .pairs
            .iter()
            .position(|(v, p)| v.as_slice() == vs && p.as_slice() == ps)
            .map(|n| n as u32)
    }
    pub(crate) fn record_provisioned_dxil(
        &mut self,
        list: GraphicsHandle,
        cmd: GraphicsCommand,
    ) -> Result<(), GraphicsError> {
        if self.provisioned_dxil.is_none() {
            return Err(GraphicsError::NativeMetalRequired);
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported("DXIL requires a direct list"));
        }
        cl.commands.push(cmd);
        Ok(())
    }

    pub fn cmd_set_primitive_topology(
        &mut self,
        list: GraphicsHandle,
        topology: u32,
    ) -> Result<(), GraphicsError> {
        // Console topologies 6 (triangle fan), 17 (rectangles), 18 (line
        // loop), 19 (quads) and 20 (quad strip) execute as triangle lists
        // in Xenora's model (every draw path is triangle-list), matching
        // larp's host lowering. Topology 5 (triangle strip) is recorded
        // the same way; execution expands it to a triangle list at draw
        // staging (see `triangle_strip_positions` below and the V44
        // staging expansion), because a strip needs alternate winding
        // and a different index order that a contiguous list draw
        // cannot express. Other values stay rejected.
        match topology {
            4 => {}
            5 => {
                static TOPOLOGY5_LOG_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                if submit_sync_log_sample(&TOPOLOGY5_LOG_COUNT).is_some() {
                    eprintln!(
                        "[topology] console topology 5 (triangle strip) recorded for staging expansion"
                    );
                }
            }
            6 | 17 | 18 | 19 | 20 => {
                static TOPOLOGY_LOG_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                if submit_sync_log_sample(&TOPOLOGY_LOG_COUNT).is_some() {
                    eprintln!(
                        "[topology] console topology {topology} lowered to triangle list"
                    );
                }
            }
            _ => return Err(GraphicsError::Unsupported("primitive topology")),
        }
        let cl = self.recording_list(list)?;
        if cl.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported("topology requires direct list"));
        }
        cl.commands.push(GraphicsCommand::SetPrimitiveTopology { topology });
        Ok(())
    }

}

/// Triangle-strip to triangle-list expansion as strip-relative vertex
/// positions: triangle `i` (0-based) of a strip with `count` vertices
/// is `(i, i+1, i+2)` for even `i` and `(i+1, i, i+2)` for odd `i`, so
/// successive triangles keep the strip's winding (for example
/// `(0,1,2), (2,1,3), (2,3,4)`). Fewer than three vertices form no
/// triangle. There is no primitive-index restart: console list
/// topology 5 is the plain triangle strip, and a guest that breaks a
/// strip with a repeated vertex still expands correctly because the
/// repeated positions make the seam triangles degenerate in the list
/// exactly as in the strip.
///
/// Canonical home for the graphics module: the V44 staging expansion
/// (`phoenix_v44_parts/impl_v44.rs`) and the D3D12 service layer
/// (`services/d3d12_device/dxil.rs`, via a thin delegating wrapper)
/// both use this one definition.
pub(crate) fn triangle_strip_positions(count: u32) -> impl Iterator<Item = [u32; 3]> {
    (0..count.saturating_sub(2)).map(|i| {
        if i % 2 == 0 {
            [i, i + 1, i + 2]
        } else {
            [i + 1, i, i + 2]
        }
    })
}
