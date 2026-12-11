impl NativeCompute {
    fn run_profiled_words(
        &self,
        source: &str,
        entry: &str,
        input: &[u32],
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        validate_words(source, entry, input)?;
        autoreleasepool(|_| self.run_sized(source, entry, ComputeInput::Words(input), group_width))
    }

    fn run(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
    ) -> Result<RunProfile, MetalError> {
        self.run_sized(source, entry, input, None)
    }

    /// [`Self::run`] with an optional explicit threadgroup width; `None` keeps
    /// the default sizing.
    fn run_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
    ) -> Result<RunProfile, MetalError> {
        let host_start = self.begin_submission();
        self.wait(self.submit_sized(source, entry, input, group_width, None, host_start)?)
    }

    fn submit_sized(
        &self,
        source: &str,
        entry: &str,
        input: ComputeInput<'_>,
        group_width: Option<usize>,
        gate: Option<&ProtocolObject<dyn MTLSharedEvent>>,
        host_start: Instant,
    ) -> Result<Submission<'_>, MetalError> {
        self.submissions().check_capacity()?;
        let (pipeline, library_seconds, pipeline_seconds) =
            self.prepare_compute_pipeline(source, entry)?;

        let limit = self.pipeline_group_width_limit(&pipeline);
        let width = match group_width {
            Some(width) if (1..=limit).contains(&width) => width,
            Some(width) => {
                return Err(MetalError::new(
                    "threadgroup width",
                    format!("expected a nonzero width at most {limit}, got {width}"),
                ));
            }
            None => MAX_THREADS_PER_GROUP.min(input.len()).min(limit),
        };
        if width == 0 || input.len().div_ceil(width) > MAX_GROUPS {
            return Err(MetalError::new(
                "dispatch bounds",
                "device or pipeline would require too many groups",
            ));
        }

        let flat = matches!(input, ComputeInput::FlatWords(_));
        let output_word_count = input.len() * if flat { 4 } else { 1 };
        let byte_len = output_word_count * size_of::<u32>();
        if byte_len > self.device.maxBufferLength() {
            return Err(MetalError::new(
                "buffer bounds",
                "fixture exceeds device buffer limit",
            ));
        }
        let alloc_start = Instant::now();
        let mut pool = self
            .buffer_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut input_buffer = match input {
            ComputeInput::Words(words)
            | ComputeInput::WordsZeroed(words)
            | ComputeInput::FlatWords(words) => Some(pool.acquire(&self.device, words)?),
            ComputeInput::SampledTexture { coords, .. } => {
                Some(pool.acquire(&self.device, coords)?)
            }
            ComputeInput::WordsImage { words, .. }
            | ComputeInput::WordsImageStore { words, .. }
            | ComputeInput::WordsSampled { words, .. } => Some(pool.acquire(&self.device, words)?),
            ComputeInput::Texture(..) => None,
        };
        let words = if flat || matches!(input, ComputeInput::WordsZeroed(_)) {
            vec![0; output_word_count]
        } else {
            vec![0xA5A5_A5A5; input.len()]
        };
        let output_buffer = match pool.acquire(&self.device, &words) {
            Ok(buffer) => buffer,
            Err(error) => {
                if let Some(input) = input_buffer.take() {
                    pool.release(input);
                }
                return Err(error);
            }
        };
        let alloc_seconds = alloc_start.elapsed().as_secs_f64();
        drop(pool);
        let mut table = self.submissions();
        if let Err(error) = table.check_capacity() {
            drop(table);
            self.recycle_buffers(vec![RetiredBuffers {
                inputs: vec![input_buffer],
                outputs: vec![output_buffer],
            }]);
            return Err(error);
        }
        let id = table.next_id;
        table.next_id = match id.checked_add(1) {
            Some(next) => next,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new("submission", "submission ids exhausted"));
            }
        };
        let encode_start = Instant::now();
        let command = match self.queue.commandBufferWithUnretainedReferences() {
            Some(command) => command,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "commandBuffer",
                    "command buffer creation failed",
                ));
            }
        };
        if let Some(gate) = gate {
            command.encodeWaitForEvent_value(gate.as_ref(), 1);
        }
        let encoder = match command.computeCommandEncoder() {
            Some(encoder) => encoder,
            None => {
                drop(table);
                self.recycle_buffers(vec![RetiredBuffers {
                    inputs: vec![input_buffer],
                    outputs: vec![output_buffer],
                }]);
                return Err(MetalError::new(
                    "computeCommandEncoder",
                    "compute encoder creation failed",
                ));
            }
        };
        encoder.setComputePipelineState(&pipeline);
        // SAFETY: All resources are live, initialized, and were allocated by
        // this device. The kernel uses one input at index zero and writes the
        // separate output buffer at index one. Both buffer offsets are zero.
        unsafe {
            match input {
                ComputeInput::Texture(texture, _) => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::SampledTexture {
                    texture, sampler, ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                }
                ComputeInput::WordsImage { texture, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                }
                ComputeInput::WordsImageStore { texture, fault, .. } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::WordsSampled {
                    texture,
                    sampler,
                    fault,
                    ..
                } => {
                    encoder.setTexture_atIndex(Some(texture), 0);
                    encoder.setSamplerState_atIndex(Some(sampler), 0);
                    encoder.setBuffer_offset_atIndex(Some(fault), 0, 2);
                }
                ComputeInput::Words(..)
                | ComputeInput::WordsZeroed(..)
                | ComputeInput::FlatWords(..) => {}
            }
            if let Some(buffer) = input_buffer.as_deref() {
                encoder.setBuffer_offset_atIndex(Some(buffer), 0, 0);
            }
            encoder.setBuffer_offset_atIndex(Some(&output_buffer), 0, 1);
        }
        encoder.dispatchThreads_threadsPerThreadgroup(size(input.len()), size(width));
        encoder.endEncoding();
        let encode_seconds = encode_start.elapsed().as_secs_f64();
        let (texture, sampler, fault) = match input {
            ComputeInput::FlatWords(_) => (None, None, None),
            ComputeInput::Texture(texture, _) => (Some(texture.retain()), None, None),
            ComputeInput::SampledTexture {
                texture, sampler, ..
            } => (Some(texture.retain()), Some(sampler.retain()), None),
            ComputeInput::WordsImage { texture, .. } => (Some(texture.retain()), None, None),
            ComputeInput::WordsImageStore { texture, fault, .. } => {
                (Some(texture.retain()), None, Some(fault.retain()))
            }
            ComputeInput::WordsSampled {
                texture,
                sampler,
                fault,
                ..
            } => (
                Some(texture.retain()),
                Some(sampler.retain()),
                Some(fault.retain()),
            ),
            ComputeInput::Words(_) | ComputeInput::WordsZeroed(_) => (None, None, None),
        };
        let resources = InFlightResources {
            command,
            _pipelines: vec![pipeline],
            _inputs: vec![input_buffer],
            outputs: vec![output_buffer],
            _texture: texture,
            _sampler: sampler,
            _fault: fault,
            gate: gate.map(Message::retain),
            word_counts: vec![output_word_count],
            output_slots: Vec::new(),
        };
        let commit_start = Instant::now();
        resources.command.commit();
        let commit_seconds = commit_start.elapsed().as_secs_f64();
        table.entries.insert(
            id,
            SubmissionEntry {
                resources: Some(resources),
                result: Ok(SubmissionResult::Single(RunProfile {
                    library_seconds,
                    pipeline_seconds,
                    gpu_seconds: 0.0,
                    host_seconds: 0.0,
                    alloc_seconds,
                    encode_seconds,
                    commit_seconds,
                    wait_seconds: 0.0,
                    readback_seconds: 0.0,
                    output: words,
                })),
                host_start,
                command_count: 1,
                abandoned: false,
                waiting: false,
            },
        );
        Ok(Submission { context: self, id })
    }

    fn compile_library(
        &self,
        source: &str,
        options: &MTLCompileOptions,
    ) -> Result<CachedLibrary, MetalError> {
        // Memoize by full source plus the compile-option state read back from
        // `options` (see `LibraryCacheKey`). The lock is held only to look up
        // or insert; compilation runs outside it, so concurrent misses may
        // compile the same source twice and keep the stored library. A
        // poisoned lock compiles uncached rather than trusting the map.
        let key = LibraryCacheKey {
            source: source.into(),
            math_mode: options.mathMode(),
            math_floating_point_functions: options.mathFloatingPointFunctions(),
        };
        let compile = |uncached_source: &str| {
            self.device
                .newLibraryWithSource_options_error(
                    &NSString::from_str(uncached_source),
                    Some(options),
                )
                .map_err(|error| {
                    MetalError::new(
                        "newLibraryWithSource",
                        error.localizedDescription().to_string(),
                    )
                })
        };
        match self.libraries.lock() {
            Ok(cache) => {
                if let Some(hit) = cache.get(&key) {
                    return Ok(Retained::clone(hit));
                }
            }
            Err(_) => return compile(source),
        }
        let library = compile(source)?;
        match self.libraries.lock() {
            Ok(mut cache) => {
                let room = cache.len() < MAX_CACHED_LIBRARIES;
                Ok(match cache.entry(key) {
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        Retained::clone(entry.into_mut())
                    }
                    std::collections::hash_map::Entry::Vacant(entry) if room => {
                        Retained::clone(entry.insert(library))
                    }
                    std::collections::hash_map::Entry::Vacant(_) => library,
                })
            }
            Err(_) => Ok(library),
        }
    }

    fn prepare_compute_pipeline(
        &self,
        source: &str,
        entry: &str,
    ) -> Result<(ComputePipeline, f64, f64), MetalError> {
        let shader_validation = crate::archive::current_shader_validation();
        // Device identity is fixed by this context. All misses use the same
        // compile options (safe math, precise functions, default language,
        // no macros) and unspecialized functions. Any configurable options
        // must become part of the key before they are used here.
        let mut cache = self
            .compute_pipelines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = cache.iter().position(|cached| {
            cached.source.as_ref() == source
                && cached.entry.as_ref() == entry
                && cached.shader_validation == shader_validation
        }) {
            let cached = cache.remove(index).expect("position in the locked cache");
            let pipeline = cached.pipeline.clone();
            cache.push_back(cached);
            return Ok((pipeline, 0.0, 0.0));
        }

        // Serialize cache misses in this context so concurrent requests for
        // one key share the same build. The submission table is unlocked here.
        let options = compile_options()?;
        let library_start = Instant::now();
        let library = self.compile_library(source, &options)?;
        let library_seconds = library_start.elapsed().as_secs_f64();
        let function = find_function(&library, entry)?;
        let pipeline_start = Instant::now();
        let pipeline = {
            let mut archive_guard = self
                .binary_archives
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !archive_guard.is_empty() {
                if archive_guard
                    .iter()
                    .any(|archive| archive.shader_validation() != shader_validation)
                {
                    return Err(MetalError::new(
                        "prepare_compute_pipeline",
                        "attached binary archive validation mode does not match MTL_SHADER_VALIDATION",
                    ));
                }
                // Search every attached shard; harvest into the
                // FNV-selected shard for this (source, entry) key.
                let shard = crate::archive::shard_index(
                    crate::archive::fnv1a_64(&[source.as_bytes(), entry.as_bytes()]),
                    archive_guard.len(),
                );
                let built =
                    crate::archive::PipelineBinaryArchive::compile_compute_pipeline_with_archives(
                        &self.device,
                        &function,
                        &mut archive_guard[..],
                    )?;
                archive_guard[shard].add_compute_function(&function)?;
                self.maybe_autosave_shard(&mut archive_guard[..], shard);
                built
            } else {
                self.device
                    .newComputePipelineStateWithFunction_error(&function)
                    .map_err(|error| {
                        MetalError::new(
                            "newComputePipelineStateWithFunction",
                            error.localizedDescription().to_string(),
                        )
                    })?
            }
        };
        let pipeline_seconds = pipeline_start.elapsed().as_secs_f64();
        if shader_validation {
            verify_shader_validation(&pipeline)?;
        }

        // Bound owned key text to 1 MiB. A valid oversized key can run
        // uncached, so this budget does not alter source or entry validation.
        if entry.len() <= MAX_SOURCE_BYTES.saturating_sub(source.len()) {
            if cache.len() == MAX_CACHED_PIPELINES {
                cache.pop_front();
            }
            cache.push_back(CachedPipeline {
                source: source.into(),
                entry: entry.into(),
                shader_validation,
                pipeline: pipeline.clone(),
            });
        }
        Ok((pipeline, library_seconds, pipeline_seconds))
    }

    fn pipeline_group_width_limit(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    ) -> usize {
        self.device
            .maxThreadsPerThreadgroup()
            .width
            .min(pipeline.maxTotalThreadsPerThreadgroup())
    }

    pub(crate) fn run_resident_words(
        &self,
        source: &str,
        entry: &str,
        input: &ProtocolObject<dyn MTLBuffer>,
        output: &ProtocolObject<dyn MTLBuffer>,
        word_count: usize,
        residency_set: &ProtocolObject<dyn MTLResidencySet>,
    ) -> Result<(), MetalError> {
        if word_count == 0 || word_count > MAX_GRID_WORDS {
            return Err(MetalError::new(
                "grid bounds",
                format!("expected 1 to {MAX_GRID_WORDS} resident compute words"),
            ));
        }
        validate_source(source, &[entry])?;
        let required_bytes = word_count
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| MetalError::new("buffer bounds", "word count byte size overflow"))?;
        if input.length() < required_bytes || output.length() < required_bytes {
            return Err(MetalError::new(
                "buffer bounds",
                "resident input or output buffer is smaller than the dispatched word count",
            ));
        }
        let (pipeline, _, _) = self.prepare_compute_pipeline(source, entry)?;
        let width_limit = self.pipeline_group_width_limit(&pipeline);
        let group_width = word_count
            .min(MAX_THREADS_PER_GROUP)
            .min(width_limit)
            .max(1);

        autoreleasepool(|_| {
            let command = self
                .queue
                .commandBuffer()
                .ok_or_else(|| MetalError::new("commandBuffer", "failed to create buffer"))?;
            if !command.respondsToSelector(sel!(useResidencySet:)) {
                return Err(MetalError::new(
                    MetalError::RESIDENCY_UNAVAILABLE,
                    "MTLCommandBuffer lacks useResidencySet:",
                ));
            }
            command.useResidencySet(residency_set);

            let encoder = command.computeCommandEncoder().ok_or_else(|| {
                MetalError::new("computeCommandEncoder", "failed to create compute encoder")
            })?;
            encoder.setComputePipelineState(&pipeline);
            // SAFETY: Input and output buffers stay retained on this thread until
            // complete_command waits for GPU completion; indices 0 and 1 match the
            // trusted MSL fixture ABI and neither slice aliases.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(input), 0, 0);
                encoder.setBuffer_offset_atIndex(Some(output), 0, 1);
            }
            encoder.dispatchThreads_threadsPerThreadgroup(size(word_count), size(group_width));
            encoder.endEncoding();
            complete_command(&command)
        })
    }

}
