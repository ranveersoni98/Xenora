impl NativeCompute {
    /// Run trusted MSL and report the measured compilation and execution stages.
    ///
    /// Applies the same bounds and completion checks as [`Self::run_words`].
    ///
    /// # Errors
    ///
    /// Returns an error for out-of-policy input sizes, compilation, resource setup,
    /// dispatch or completion failure.
    pub fn run_words_profiled(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<RunProfile, MetalError> {
        self.run_profiled_words(source, entry, input, None)
    }

    /// Submit trusted MSL with read-only words at buffer 0 and output words at buffer 1.
    ///
    /// The trusted-kernel requirements of [`Self::run_words`] apply.
    /// Use [`Self::wait`] to collect the result.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid input or source, compilation or dispatch
    /// setup failure, or a full in-flight table.
    pub fn submit_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<Submission<'_>, MetalError> {
        autoreleasepool(|_| {
            let host_start = self.begin_submission();
            validate_words(source, entry, input)?;
            self.submit_sized(
                source,
                entry,
                ComputeInput::Words(input),
                None,
                None,
                host_start,
            )
        })
    }

    #[doc(hidden)]
    pub fn submit_words_gated(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
    ) -> Result<(Submission<'_>, SubmissionGate), MetalError> {
        autoreleasepool(|_| {
            let host_start = self.begin_submission();
            validate_words(source, entry, input)?;
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "gate creation failed"))?;
            let submission = self.submit_sized(
                source,
                entry,
                ComputeInput::Words(input),
                None,
                Some(&event),
                host_start,
            )?;
            Ok((submission, SubmissionGate { event }))
        })
    }

    /// Submit independent or intentionally ordered compute commands in one command buffer.
    ///
    /// Each tuple is `(source, entry, input, output_slot)`. Distinct slots are
    /// independent and receive their own output buffers; a reused slot shares
    /// one output buffer. Dispatches are encoded with the concurrent dispatch
    /// type when the runtime offers it, so independent dispatches may overlap.
    /// Whenever slots are reused, a buffer-scope barrier is encoded between
    /// consecutive dispatches so a later dispatch can read an earlier write.
    /// Slots must be below the batch length. The trusted-kernel requirements of
    /// [`Self::submit_words`] apply to every command. Use [`Self::wait_batch`]
    /// with the returned token to collect every output.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty or oversized batch, an invalid output
    /// slot, a per-command validation failure, resource or encoding failure, or
    /// a full in-flight or queued-command table.
    pub fn submit_words_batch(
        &self,
        commands: &[(&str, &str, &[u32], usize)],
    ) -> Result<Submission<'_>, MetalError> {
        autoreleasepool(|_| {
            let specs: Vec<BatchCommandSpec<'_>> = commands
                .iter()
                .map(|&(source, entry, input, output_slot)| BatchCommandSpec {
                    source,
                    entry,
                    input,
                    output_slot,
                })
                .collect();
            self.submit_words_batch_inner(&specs, None)
        })
    }

    #[doc(hidden)]
    pub fn submit_words_batch_gated(
        &self,
        commands: &[(&str, &str, &[u32], usize)],
    ) -> Result<(Submission<'_>, SubmissionGate), MetalError> {
        autoreleasepool(|_| {
            let specs: Vec<BatchCommandSpec<'_>> = commands
                .iter()
                .map(|&(source, entry, input, output_slot)| BatchCommandSpec {
                    source,
                    entry,
                    input,
                    output_slot,
                })
                .collect();
            let event = self
                .device
                .newSharedEvent()
                .ok_or_else(|| MetalError::new("newSharedEvent", "gate creation failed"))?;
            let submission = self.submit_words_batch_inner(&specs, Some(&event))?;
            Ok((submission, SubmissionGate { event }))
        })
    }

    fn submit_words_batch_inner(
        &self,
        commands: &[BatchCommandSpec<'_>],
        gate: Option<&ProtocolObject<dyn MTLSharedEvent>>,
    ) -> Result<Submission<'_>, MetalError> {
        let host_start = self.begin_submission();
        if commands.is_empty() || commands.len() > MAX_BATCH_COMMANDS {
            return Err(MetalError::new(
                "batch bounds",
                format!("expected 1..={MAX_BATCH_COMMANDS} commands"),
            ));
        }
        for (index, command) in commands.iter().enumerate() {
            validate_words(command.source, command.entry, command.input)?;
            if command.output_slot >= commands.len() {
                return Err(MetalError::new(
                    "batch output slot",
                    format!(
                        "command {index} names slot {}, outside 0..{}",
                        command.output_slot,
                        commands.len()
                    ),
                ));
            }
        }
        self.submissions().check_batch_capacity(commands.len())?;

        let mut pipelines = Vec::with_capacity(commands.len());
        let mut widths = Vec::with_capacity(commands.len());
        let mut build_times = Vec::with_capacity(commands.len());
        for command in commands {
            let (pipeline, library_seconds, pipeline_seconds) =
                self.prepare_compute_pipeline(command.source, command.entry)?;
            let limit = self.pipeline_group_width_limit(&pipeline);
            let width = MAX_THREADS_PER_GROUP.min(command.input.len()).min(limit);
            if width == 0 || command.input.len().div_ceil(width) > MAX_GROUPS {
                return Err(MetalError::new(
                    "dispatch bounds",
                    "device or pipeline would require too many groups",
                ));
            }
            Self::validate_dispatch_counts(
                checked_threadgroups(command.input.len(), width)?,
                0,
                0,
                0,
            )?;
            pipelines.push(pipeline);
            widths.push(width);
            build_times.push((library_seconds, pipeline_seconds));
        }

        let slot_count = commands
            .iter()
            .map(|command| command.output_slot)
            .max()
            .expect("a nonempty batch has a maximum slot")
            + 1;
        let mut slot_words = vec![0_usize; slot_count];
        for command in commands {
            let words = &mut slot_words[command.output_slot];
            *words = (*words).max(command.input.len());
        }
        for &words in &slot_words {
            let byte_len = words.checked_mul(size_of::<u32>()).ok_or_else(|| {
                MetalError::new("buffer bounds", "batch output byte count overflowed")
            })?;
            if byte_len > self.device.maxBufferLength() {
                return Err(MetalError::new(
                    "buffer bounds",
                    "batch output exceeds device buffer limit",
                ));
            }
        }

        let alloc_start = Instant::now();
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut inputs = Vec::with_capacity(commands.len());
        for command in commands {
            match pool.acquire(&self.device, command.input) {
                Ok(buffer) => inputs.push(Some(buffer)),
                Err(error) => {
                    for input in inputs.into_iter().flatten() {
                        pool.release(input);
                    }
                    return Err(error);
                }
            }
        }
        // Fill each output slot directly in shared storage instead of
        // building a host poison vector per slot and copying it into Metal
        // (see BufferPool::acquire_filled). Byte counts were already
        // overflow- and device-limit-checked above.
        let mut outputs = Vec::with_capacity(slot_count);
        for &words in &slot_words {
            match pool.acquire_filled(&self.device, words * size_of::<u32>(), 0xA5A5_A5A5) {
                Ok(buffer) => outputs.push(buffer),
                Err(error) => {
                    for input in inputs.into_iter().flatten() {
                        pool.release(input);
                    }
                    for output in outputs {
                        pool.release(output);
                    }
                    return Err(error);
                }
            }
        }
        let alloc_seconds = alloc_start.elapsed().as_secs_f64();
        drop(pool);

        let mut table = self.submissions();
        if let Err(error) = table.check_batch_capacity(commands.len()) {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
            return Err(error);
        }
        let id = table.next_id;
        table.next_id = match id.checked_add(1) {
            Some(next) => next,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                return Err(MetalError::new("submission", "submission ids exhausted"));
            }
        };
        let command = match self.queue.commandBufferWithUnretainedReferences() {
            Some(command) => command,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                return Err(MetalError::new(
                    "commandBuffer",
                    "command buffer creation failed",
                ));
            }
        };
        if let Some(gate) = gate {
            // Deliberately not CPU-held before encoding, unlike the
            // timeline/presentation/fence waits: this gate's handle is
            // vended to the caller only after this submit returns, so
            // no one can open it while this call runs and holding for
            // it here would deadlock. Opening the gate later than
            // Metal's ~5 s GPU event-wait window can therefore still
            // fail this buffer; closing that needs deferred commit
            // (hold the uncommitted buffer until the gate opens), not
            // a CPU hold inside this submission call.
            command.encodeWaitForEvent_value(gate.as_ref(), 1);
        }

        let encode_start = Instant::now();
        // Ask for concurrent dispatch so independent dispatches can overlap
        // instead of draining the GPU between each one. Ordering then belongs
        // to the encoder, so a dependent dispatch gets an explicit buffer
        // barrier below. Devices without concurrent support return an
        // equivalent serial encoder; `dispatchType` reports which was made.
        let encoder = command
            .computeCommandEncoderWithDispatchType(MTLDispatchType::Concurrent)
            .or_else(|| command.computeCommandEncoder());
        let Some(encoder) = encoder else {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
            return Err(MetalError::new(
                "computeCommandEncoder",
                "compute encoder creation failed",
            ));
        };
        let concurrent_dispatches = if encoder.dispatchType() == MTLDispatchType::Concurrent {
            commands.len()
        } else {
            0
        };
        // Resolve the barrier selector once per batch, not once per barrier.
        let has_buffer_barrier = encoder.respondsToSelector(sel!(memoryBarrierWithScope:));
        // Distinct slots give every dispatch its own input and output buffer,
        // so no dispatch can observe another's write and none needs a barrier.
        // A reused slot shares one output buffer, so keep a barrier between
        // every consecutive pair (conservative across the whole batch).
        let dependent = !batch_slots_are_distinct(commands);
        // A compute encoder keeps its bindings until they change, so a batch
        // that repeats a pipeline or an output slot would otherwise re-encode
        // the same state once per dispatch. Barriers do not reset bindings.
        let mut bindings = BatchBindings::default();
        for (index, fixture) in commands.iter().enumerate() {
            if bindings.pipeline_changed(Retained::as_ptr(&pipelines[index]) as usize) {
                encoder.setComputePipelineState(&pipelines[index]);
            }
            // SAFETY: Every input and output slot is live, initialized and
            // allocated by this device. Each kernel reads buffer zero and
            // writes buffer one at offset zero; the barrier does not release
            // ownership of either buffer.
            unsafe {
                encoder.setBuffer_offset_atIndex(inputs[index].as_deref(), 0, 0);
                if bindings.output_changed(fixture.output_slot) {
                    encoder.setBuffer_offset_atIndex(Some(&outputs[fixture.output_slot]), 0, 1);
                }
            }
            encoder.dispatchThreads_threadsPerThreadgroup(
                size(fixture.input.len()),
                size(widths[index]),
            );
            if dependent && index + 1 < commands.len() {
                if !has_buffer_barrier {
                    drop(table);
                    self.recycle_buffers(vec![RetiredBuffers { inputs, outputs }]);
                    return Err(MetalError::new(
                        "memoryBarrierWithScope",
                        "this Metal runtime lacks compute buffer barriers",
                    ));
                }
                encoder.memoryBarrierWithScope(MTLBarrierScope::Buffers);
            }
        }
        encoder.endEncoding();
        let encode_seconds = encode_start.elapsed().as_secs_f64();
        let barriers = if dependent { commands.len() - 1 } else { 0 };
        self.batch_barriers.store(barriers, Ordering::Relaxed);
        self.batch_concurrent_dispatches
            .store(concurrent_dispatches, Ordering::Relaxed);

        let resources = InFlightResources {
            command,
            _pipelines: pipelines,
            _inputs: inputs,
            outputs,
            _texture: None,
            _sampler: None,
            _fault: None,
            gate: gate.map(Message::retain),
            word_counts: slot_words,
            output_slots: commands.iter().map(|c| c.output_slot).collect(),
        };
        let profiles = commands
            .iter()
            .zip(&resources.output_slots)
            .zip(&build_times)
            .map(
                |((_fixture, slot), (library_seconds, pipeline_seconds))| RunProfile {
                    library_seconds: *library_seconds,
                    pipeline_seconds: *pipeline_seconds,
                    gpu_seconds: 0.0,
                    gpu_start_delay_seconds: 0.0,
                    host_seconds: 0.0,
                    alloc_seconds,
                    encode_seconds: 0.0,
                    commit_seconds: 0.0,
                    wait_seconds: 0.0,
                    readback_seconds: 0.0,
                    // Readback destination only: retire() overwrites every
                    // word from the completed slot buffers before this is
                    // observable (and drops it unread on error).
                    output: Vec::with_capacity(resources.word_counts[*slot]),
                },
            )
            .collect();
        let mut batch = BatchProfile {
            commands: profiles,
            gpu_seconds: 0.0,
            host_seconds: 0.0,
            encode_seconds,
            commit_seconds: 0.0,
            wait_seconds: 0.0,
            readback_seconds: 0.0,
        };
        let commit_start = Instant::now();
        resources.command.commit();
        let commit_seconds = commit_start.elapsed().as_secs_f64();
        let committed_host_seconds = crate::timeline::mach_host_seconds();
        batch.commit_seconds = commit_seconds;
        table.entries.insert(
            id,
            SubmissionEntry {
                resources: Some(resources),
                result: Ok(SubmissionResult::Batch(batch)),
                host_start,
                committed_host_seconds,
                command_count: commands.len(),
                abandoned: false,
                waiting: false,
            },
        );
        Ok(Submission { context: self, id })
    }

    /// Wait for this context's submission and return its readback and timings.
    ///
    /// # Errors
    ///
    /// Returns an error for a token from another context, a batch token, an
    /// unknown submission, or a Metal completion failure.
    pub fn wait(&self, submission: Submission<'_>) -> Result<RunProfile, MetalError> {
        if !std::ptr::eq(self, submission.context) {
            return Err(MetalError::new(
                "submission",
                "token belongs to another context",
            ));
        }
        autoreleasepool(|_| {
            let id = submission.id;
            std::mem::forget(submission);
            let (result, host_seconds) = self.take_result(id)?;
            self.retire_completed();
            let SubmissionResult::Single(mut profile) = result else {
                return Err(MetalError::new("submission", "token belongs to a batch"));
            };
            if let Some(host_seconds) = host_seconds {
                profile.host_seconds = host_seconds;
            }
            Ok(profile)
        })
    }

    /// Wait for this context's batch and return one profile per command.
    ///
    /// The returned profiles are in submission order. Because one command
    /// buffer carries the batch, its whole-buffer timings are repeated in each
    /// profile's `gpu_seconds`, `host_seconds`, `encode_seconds`,
    /// `commit_seconds`, `wait_seconds` and `readback_seconds` fields. The
    /// `output` field is read from that command's output slot after the whole
    /// batch completes, so commands sharing a slot see its final contents.
    ///
    /// # Errors
    ///
    /// Returns an error for a token from another context, a single-submission
    /// token, an unknown batch, or a Metal completion failure.
    pub fn wait_batch(&self, submission: Submission<'_>) -> Result<Vec<RunProfile>, MetalError> {
        if !std::ptr::eq(self, submission.context) {
            return Err(MetalError::new(
                "submission",
                "token belongs to another context",
            ));
        }
        autoreleasepool(|_| {
            let id = submission.id;
            std::mem::forget(submission);
            let (result, host_seconds) = self.take_result(id)?;
            self.retire_completed();
            let SubmissionResult::Batch(batch) = result else {
                return Err(MetalError::new(
                    "submission",
                    "token belongs to a single dispatch",
                ));
            };
            let BatchProfile {
                mut commands,
                gpu_seconds,
                host_seconds: batch_host_seconds,
                encode_seconds,
                commit_seconds,
                wait_seconds,
                readback_seconds,
                ..
            } = batch;
            let host_seconds = host_seconds.unwrap_or(batch_host_seconds);
            for profile in &mut commands {
                profile.gpu_seconds = gpu_seconds;
                profile.host_seconds = host_seconds;
                profile.encode_seconds = encode_seconds;
                profile.commit_seconds = commit_seconds;
                profile.wait_seconds = wait_seconds;
                profile.readback_seconds = readback_seconds;
            }
            Ok(commands)
        })
    }

    fn take_result(&self, id: u64) -> Result<(SubmissionResult, Option<f64>), MetalError> {
        let unknown = || MetalError::new("submission", "unknown submission id");
        let command = {
            let mut table = self.submissions();
            let entry = table.entries.get_mut(&id).ok_or_else(unknown)?;
            entry.resources.as_ref().map(|resources| {
                entry.waiting = true;
                resources.command.clone()
            })
        };
        let wait_seconds = command.map_or(0.0, |command| {
            // Keep the table available to other submitters while Metal waits.
            let start = Instant::now();
            command.waitUntilCompleted();
            start.elapsed().as_secs_f64()
        });

        let (mut result, host_seconds, retired) = {
            let mut table = self.submissions();
            let entry = table.entries.get_mut(&id).ok_or_else(unknown)?;
            entry.waiting = false;
            let mut retired = None;
            let host_seconds = if let Some(resources) = &entry.resources {
                let status = resources.command.status();
                if !is_terminal(status) {
                    entry.abandoned = true;
                    check_command_status(&resources.command, status)?;
                }
                retired = entry.retire(status);
                None
            } else {
                Some(entry.host_start.elapsed().as_secs_f64())
            };
            let result = table.entries.remove(&id).ok_or_else(unknown)?.result;
            (result, host_seconds, retired)
        };
        if let Some(buffers) = retired {
            self.recycle_buffers(vec![buffers]);
        }
        match &mut result {
            Ok(SubmissionResult::Single(profile)) => profile.wait_seconds = wait_seconds,
            Ok(SubmissionResult::Batch(batch)) => batch.wait_seconds = wait_seconds,
            Err(..) => {}
        }
        Ok((result?, host_seconds))
    }
}

/// Whether every command in a batch writes a distinct output slot.
///
/// Distinct slots mean each dispatch owns its input and output buffers, so no
/// dispatch can observe another's write and they may run concurrently without
/// a barrier. A reused slot shares one output buffer, so the batch keeps a
/// buffer barrier between consecutive dispatches.
fn batch_slots_are_distinct(commands: &[BatchCommandSpec<'_>]) -> bool {
    commands.iter().enumerate().all(|(index, command)| {
        commands[..index]
            .iter()
            .all(|earlier| earlier.output_slot != command.output_slot)
    })
}

/// Encoder state that survives between dispatches in one batch.
///
/// A compute encoder keeps the last pipeline and buffer bindings until they
/// are replaced, so encoding an unchanged binding again is host overhead with
/// no GPU effect. Identities are opaque integers (the production caller passes
/// a retained object's address); only equality is ever used.
#[derive(Default)]
struct BatchBindings {
    pipeline: Option<usize>,
    output_slot: Option<usize>,
}

impl BatchBindings {
    /// Records a pipeline identity and reports whether it must be encoded.
    fn pipeline_changed(&mut self, pipeline: usize) -> bool {
        if self.pipeline == Some(pipeline) {
            return false;
        }
        self.pipeline = Some(pipeline);
        true
    }

    /// Records an output-slot binding and reports whether it must be encoded.
    fn output_changed(&mut self, slot: usize) -> bool {
        if self.output_slot == Some(slot) {
            return false;
        }
        self.output_slot = Some(slot);
        true
    }
}

#[cfg(test)]
#[test]
fn batch_slots_are_distinct_only_without_reuse() {
    fn spec(slot: usize) -> BatchCommandSpec<'static> {
        BatchCommandSpec {
            source: "",
            entry: "",
            input: &[],
            output_slot: slot,
        }
    }
    // Independent dispatches: unique slots, no barrier needed.
    assert!(batch_slots_are_distinct(&[spec(0), spec(1), spec(2)]));
    // Any reuse makes the batch dependent, even non-adjacent reuse.
    assert!(!batch_slots_are_distinct(&[spec(0), spec(1), spec(0)]));
    assert!(!batch_slots_are_distinct(&[spec(2), spec(2)]));
}

#[cfg(test)]
#[test]
fn batch_bindings_encode_only_changed_state() {
    let mut bindings = BatchBindings::default();
    // First dispatch always binds; repeats of the same pipeline or slot do
    // not, and any change rebinds.
    assert_eq!(
        [
            bindings.pipeline_changed(7),
            bindings.pipeline_changed(7),
            bindings.pipeline_changed(9),
            bindings.pipeline_changed(9),
            bindings.pipeline_changed(7),
        ],
        [true, false, true, false, true]
    );
    assert_eq!(
        [
            bindings.output_changed(2),
            bindings.output_changed(2),
            bindings.output_changed(0),
            bindings.output_changed(0),
            bindings.output_changed(2),
        ],
        [true, false, true, false, true]
    );
    // Pipeline and slot state are tracked independently.
    assert!(!bindings.pipeline_changed(7));
    assert!(bindings.output_changed(1));
}
