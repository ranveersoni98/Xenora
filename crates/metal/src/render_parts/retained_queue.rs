// SPDX-License-Identifier: GPL-3.0-or-later

struct PendingDraw {
    command: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    fault: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    started: Option<Instant>,
    extent: [usize; 2],
    target: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
}

impl PendingDraw {
    fn finish(self) -> Result<(), MetalError> {
        self.command.waitUntilCompleted();
        let status = check_command_status(&self.command, self.command.status());
        if let Some(start) = self.started {
            let host_ns = start.elapsed().as_nanos();
            let start_gpu = self.command.GPUStartTime();
            let duration = self.command.GPUEndTime() - start_gpu;
            let gpu_ns = (start_gpu > 0.0 && duration.is_finite() && duration >= 0.0)
                .then(|| (duration * 1e9).round() as u64);
            let [width, height] = self.extent;
            eprintln!(
                "[prepared-draw] extent={width}x{height} retained={} commit_to_retire_ns={host_ns} gpu_ns={gpu_ns:?} command_ok={}",
                self.target.is_some(),
                status.is_ok()
            );
        }
        status?;
        if let Some(buffer) = self.fault {
            // SAFETY: this is the draw's own initialized, shared u32. The
            // command has completed and no other draw binds this allocation.
            let bits = unsafe { buffer.contents().cast::<u32>().as_ptr().read() };
            if bits != 0 {
                return Err(MetalError::new(
                    "V36 shader execution",
                    format!("translated graphics fault bits {bits:#x}"),
                ));
            }
        }
        Ok(())
    }
}

/// FIFO of independent retained draws on one native command queue. Only use
/// when later work does not depend on an earlier draw succeeding. A submitted
/// target must remain reserved until its completion is consumed. In particular,
/// do not alias, read or rewrite a pending target on the host. Encoding a
/// later same-queue command buffer (for example a present that samples the
/// target) is ordered after the draw by the queue itself, so it may be
/// encoded immediately after submit without a host wait.
/// How a [`RetainedDrawQueue`] reaches its `NativeCompute`: borrowed for
/// the lifetime-bound constructor, or owned through an `Arc` for queues
/// stored inside `'static` backend closures.
enum DeferredGpu<'a> {
    Borrowed(&'a NativeCompute),
    Owned(std::sync::Arc<NativeCompute>),
}

impl DeferredGpu<'_> {
    fn get(&self) -> &NativeCompute {
        match self {
            DeferredGpu::Borrowed(gpu) => gpu,
            DeferredGpu::Owned(gpu) => gpu,
        }
    }
}

#[must_use = "retire submitted draws to observe GPU errors and shader faults"]
pub struct RetainedDrawQueue<'a> {
    gpu: DeferredGpu<'a>,
    pending: std::collections::VecDeque<PendingDraw>,
    limit: usize,
}

impl NativeCompute {
    /// Make a bounded submission queue. No GPU work is created until submit.
    pub fn retained_draw_queue(&self, limit: usize) -> Result<RetainedDrawQueue<'_>, MetalError> {
        if !(1..=3).contains(&limit) {
            return Err(MetalError::new(
                "retained queue",
                "expected one to three slots",
            ));
        }
        Ok(RetainedDrawQueue {
            gpu: DeferredGpu::Borrowed(self),
            pending: std::collections::VecDeque::with_capacity(limit),
            limit,
        })
    }

    /// Make a bounded queue that owns an `Arc<NativeCompute>` clone, so it
    /// can be stored in a `'static` closure (the runner installs its device
    /// as an `Arc`). The queue keeps the device allocation alive for
    /// exactly as long as the queue exists; pending draws are finished on
    /// drop as usual.
    pub fn retained_draw_queue_from_arc(
        gpu: &std::sync::Arc<NativeCompute>,
        limit: usize,
    ) -> Result<RetainedDrawQueue<'static>, MetalError> {
        if !(1..=3).contains(&limit) {
            return Err(MetalError::new(
                "retained queue",
                "expected one to three slots",
            ));
        }
        Ok(RetainedDrawQueue {
            gpu: DeferredGpu::Owned(std::sync::Arc::clone(gpu)),
            pending: std::collections::VecDeque::with_capacity(limit),
            limit,
        })
    }
}

impl RetainedDrawQueue<'_> {
    /// Commit one checked draw without waiting. A full queue refuses submission
    /// before encoding, so the caller can retire the oldest draw and retry.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend: [f32; 4],
        target: &crate::resources::PhoenixV16Msaa,
    ) -> Result<(), MetalError> {
        if self.pending.len() >= self.limit {
            return Err(MetalError::new(
                "retained queue",
                "retire a draw before submitting",
            ));
        }
        self.submit_inner(
            prepared,
            root,
            indices,
            vertex_count,
            extent,
            fault_slot,
            blend,
            None,
            None,
            target,
        )
    }

    /// Commit one checked draw with an optional depth/stencil attachment,
    /// without waiting. Same full-queue and in-flight-target refusal as
    /// [`Self::submit`]; the caller retires the oldest draw and retries.
    /// The depth texture needs no in-flight guard of its own: same-queue
    /// command-buffer ordering serializes its reuse, and no host path
    /// rewrites it outside a waited command buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_depth_and_stencil(
        &mut self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend: [f32; 4],
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
        target: &crate::resources::PhoenixV16Msaa,
    ) -> Result<(), MetalError> {
        self.submit_inner(
            prepared,
            root,
            indices,
            vertex_count,
            extent,
            fault_slot,
            blend,
            depth,
            stencil,
            target,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_inner(
        &mut self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend: [f32; 4],
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
        target: &crate::resources::PhoenixV16Msaa,
    ) -> Result<(), MetalError> {
        if self.pending.len() >= self.limit {
            return Err(MetalError::new(
                "retained queue",
                "retire a draw before submitting",
            ));
        }
        let texture = target.checked_color_target()?;
        if self.pending.iter().any(|draw| {
            draw.target
                .as_ref()
                .is_some_and(|held| std::ptr::eq(Retained::as_ptr(held), Retained::as_ptr(texture)))
        }) {
            return Err(MetalError::new("retained queue", "target still in flight"));
        }
        self.gpu.get().encode_retained_checked(
            prepared,
            root,
            indices,
            vertex_count,
            extent,
            fault_slot,
            blend,
            depth,
            stencil,
            texture,
            Some(&mut self.pending),
        )
    }

    /// Whether the queue has no free slot for another submit.
    pub fn is_full(&self) -> bool {
        self.pending.len() >= self.limit
    }

    /// Whether `target`'s texture is still held by an unretired draw, so a
    /// new submit into it would be refused. Lets callers retire the oldest
    /// draw first instead of probing with a doomed submit.
    pub fn target_in_flight(
        &self,
        target: &crate::resources::PhoenixV16Msaa,
    ) -> Result<bool, MetalError> {
        let texture = target.checked_color_target()?;
        Ok(self.pending.iter().any(|draw| {
            draw.target
                .as_ref()
                .is_some_and(|held| std::ptr::eq(Retained::as_ptr(held), Retained::as_ptr(texture)))
        }))
    }

    /// Retire every already-completed draw without blocking, in FIFO
    /// order, returning how many were retired. Stops at the first draw
    /// still in progress; a faulting draw surfaces its error here and is
    /// consumed (later results cannot bypass it).
    pub fn retire_completed(&mut self) -> Result<usize, MetalError> {
        let mut retired = 0;
        while self.poll_oldest()? {
            retired += 1;
        }
        Ok(retired)
    }

    /// Consume one result in submission order. An error consumes only the
    /// affected draw. Returns false only when there is no outstanding work.
    pub fn wait_oldest(&mut self) -> Result<bool, MetalError> {
        let Some(draw) = self.pending.pop_front() else {
            return Ok(false);
        };
        draw.finish()?;
        Ok(true)
    }

    /// Nonblocking retirement of the oldest draw. Returns false if empty or
    /// still in progress. Later results cannot bypass an earlier fault.
    pub fn poll_oldest(&mut self) -> Result<bool, MetalError> {
        if self
            .pending
            .front()
            .is_some_and(|draw| super::is_terminal(draw.command.status()))
        {
            self.wait_oldest()
        } else {
            Ok(false)
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl Drop for RetainedDrawQueue<'_> {
    fn drop(&mut self) {
        for draw in self.pending.drain(..) {
            if let Err(error) = draw.finish() {
                eprintln!("uncollected retained draw failed: {error}");
            }
        }
    }
}
