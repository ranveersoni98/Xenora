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
/// do not present, alias, read or rewrite a pending target.
#[must_use = "retire submitted draws to observe GPU errors and shader faults"]
pub struct RetainedDrawQueue<'a> {
    gpu: &'a NativeCompute,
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
            gpu: self,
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
        let texture = target.checked_color_target()?;
        if self.pending.iter().any(|draw| {
            draw.target
                .as_ref()
                .is_some_and(|held| std::ptr::eq(Retained::as_ptr(held), Retained::as_ptr(texture)))
        }) {
            return Err(MetalError::new("retained queue", "target still in flight"));
        }
        self.gpu.encode_retained_checked(
            prepared,
            root,
            indices,
            vertex_count,
            extent,
            fault_slot,
            blend,
            None,
            None,
            texture,
            Some(&mut self.pending),
        )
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
