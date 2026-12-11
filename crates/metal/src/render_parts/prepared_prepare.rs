impl NativeCompute {
    /// Compile MSL, resolve entry points, build an `MTLRenderPipelineState` with
    /// reflection, and cache it by full pipeline state identity.
    pub fn prepare_render_pipeline(
        &self,
        desc: &PreparedPipelineDesc,
    ) -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
        if !(1..=8).contains(&desc.color_formats.len()) {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "expected 1..=8 color attachments",
            ));
        }
        if !desc.attachments.is_empty() && desc.attachments.len() != desc.color_formats.len() {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                "attachment blend state count must match color format count",
            ));
        }
        if desc.sample_count == 0
            || !self
                .device
                .supportsTextureSampleCount(desc.sample_count as usize)
        {
            return Err(MetalError::new(
                "prepare_render_pipeline",
                format!("unsupported sample count {}", desc.sample_count),
            ));
        }
        let entries_ref = [desc.entries[0].as_str(), desc.entries[1].as_str()];
        validate_source(&desc.msl, &entries_ref)?;

        let key = PreparedPipelineKey {
            msl: desc.msl.clone(),
            entries: desc.entries.clone(),
            color_formats: desc.color_formats.clone(),
            depth_format: desc.depth_format,
            sample_count: desc.sample_count,
            attachments: if desc.attachments.is_empty() {
                vec![PreparedBlendAttachment::default(); desc.color_formats.len()]
            } else {
                desc.attachments.clone()
            },
        };

        {
            let cache = self
                .render_pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = cache.get(&key) {
                return Ok(std::sync::Arc::clone(hit));
            }
        }

        // Singleflight cache misses on this key: one leader builds the
        // pipeline (holding no cache lock) and inserts it into
        // `render_pipelines` before publishing, so followers share that one
        // build instead of compiling duplicates and discarding the losers.
        // Different keys build in parallel.
        let (prepared_arc, _leader) = super::singleflight(
            &self.render_pipeline_in_flight,
            key.clone(),
            || -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
                let prepared =
                    autoreleasepool(|_| -> Result<PreparedRenderPipeline, MetalError> {
                        let options = compile_options()?;
                        let library = self.compile_library(&desc.msl, &options)?;
                        let vertex = find_function(&library, &desc.entries[0])?;
                        let fragment = find_function(&library, &desc.entries[1])?;
                        let descriptor = MTLRenderPipelineDescriptor::new();
                        descriptor.setVertexFunction(Some(&vertex));
                        descriptor.setFragmentFunction(Some(&fragment));
                        descriptor.setRasterSampleCount(desc.sample_count as usize);

                        for (index, format) in desc.color_formats.iter().enumerate() {
                            // SAFETY: color_formats.len() is validated to be in 1..=8.
                            let attachment = unsafe {
                                descriptor
                                    .colorAttachments()
                                    .objectAtIndexedSubscript(index)
                            };
                            attachment.setPixelFormat(format.metal());
                            let blend_cfg = key.attachments[index];
                            attachment.setWriteMask(blend_cfg.write_mask.metal());
                            attachment.setBlendingEnabled(blend_cfg.blend.is_some());
                            if let Some(blend) = blend_cfg.blend {
                                attachment.setSourceRGBBlendFactor(blend.source_rgb.metal());
                                attachment.setDestinationRGBBlendFactor(
                                    blend.destination_rgb.metal(),
                                );
                                attachment.setRgbBlendOperation(blend.rgb_operation.metal());
                                attachment.setSourceAlphaBlendFactor(blend.source_alpha.metal());
                                attachment
                                    .setDestinationAlphaBlendFactor(blend.destination_alpha.metal());
                                attachment.setAlphaBlendOperation(blend.alpha_operation.metal());
                            }
                        }

                        if desc.depth_format != PreparedDepthFormat::None {
                            descriptor.setDepthAttachmentPixelFormat(desc.depth_format.metal());
                            if matches!(
                                desc.depth_format,
                                PreparedDepthFormat::Depth24UnormStencil8
                                    | PreparedDepthFormat::Depth32FloatStencil8
                            ) {
                                descriptor
                                    .setStencilAttachmentPixelFormat(desc.depth_format.metal());
                            }
                        }

                        // Binary-archive discipline (mirrors the compute
                        // path): MTLBinaryArchive documents no thread
                        // safety for concurrent add/serialize/lookup, so
                        // the archive guard is held across lookup snapshot
                        // AND pipeline creation, and harvesting happens
                        // only after creation succeeds (a failed creation
                        // must not poison the shard). Archive-free builds
                        // drop the guard immediately after the empty check
                        // and stay parallel. The snapshot array also stays
                        // alive in `kept_archives` until creation completes;
                        // the descriptor's `binaryArchives` property is a
                        // `copy` property (MTLRenderPipeline.h), so it
                        // retains its own copy too.
                        let archive_shard_hash = prepared_key_hash(&key);
                        let mut pipeline_options = MTLPipelineOption::BindingInfo;
                        let mut kept_archives = None;
                        let mut archive_guard = {
                            let guard = self
                                .binary_archives
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.is_empty() {
                                None
                            } else {
                                Some(guard)
                            }
                        };
                        let mut harvest_shard: Option<usize> = None;
                        if let Some(guard) = archive_guard.as_mut() {
                            let shader_validation = crate::archive::current_shader_validation();
                            if guard
                                .iter()
                                .any(|archive| archive.shader_validation() != shader_validation)
                            {
                                return Err(MetalError::new(
                                    "prepare_render_pipeline",
                                    "attached binary archive validation mode does not match MTL_SHADER_VALIDATION",
                                ));
                            }
                            // In strict fail-on-miss mode harvesting is
                            // skipped entirely: adding functions before
                            // creation would make the creation search hit
                            // what was just added, masking a missing
                            // persisted archive entry (the exact condition
                            // FailOnBinaryArchiveMiss exists to detect).
                            let fail_on_miss = self.fail_on_binary_archive_miss();
                            if !fail_on_miss {
                                harvest_shard =
                                    Some(crate::archive::shard_index(archive_shard_hash, guard.len()));
                            }
                            for archive in guard.iter_mut() {
                                archive.record_render_lookup();
                            }
                            let archives = crate::archive::PipelineBinaryArchive::archives_array(
                                &guard[..],
                            );
                            descriptor.setBinaryArchives(Some(&archives));
                            kept_archives = Some(archives);
                            if fail_on_miss {
                                pipeline_options |= MTLPipelineOption::FailOnBinaryArchiveMiss;
                            }
                        }

                        let mut reflection: Option<
                            Retained<MTLAutoreleasedRenderPipelineReflection>,
                        > = None;
                        let pipeline = self
                            .device
                            .newRenderPipelineStateWithDescriptor_options_reflection_error(
                                &descriptor,
                                pipeline_options,
                                Some(&mut reflection),
                            )
                            .map_err(|error| {
                                MetalError::new(
                                    "newRenderPipelineStateWithDescriptor",
                                    error.localizedDescription().to_string(),
                                )
                            })?;
                        // Creation succeeded: harvest this descriptor's
                        // functions into the FNV-selected shard (still
                        // under the archive guard, so no concurrent
                        // serialize/add can touch the shard), then release
                        // the snapshot and the guard.
                        if let (Some(guard), Some(shard)) =
                            (archive_guard.as_mut(), harvest_shard)
                        {
                            guard[shard].add_render_pipeline_functions(&descriptor)?;
                            self.maybe_autosave_shard(&mut guard[..], shard);
                        }
                        drop(kept_archives);
                        drop(archive_guard);
                        let reflection = reflection.ok_or_else(|| {
                            MetalError::new(
                                "newRenderPipelineStateWithDescriptor",
                                "pipeline reflection was unavailable",
                            )
                        })?;
                        verify_render_validation(&pipeline)?;

                        let vertex_buffer_slots = collect_binding_slots(
                            &reflection.vertexBindings(),
                            MTLBindingType::Buffer,
                        );
                        let fragment_buffer_slots = collect_binding_slots(
                            &reflection.fragmentBindings(),
                            MTLBindingType::Buffer,
                        );
                        let vertex_texture_slots = collect_binding_slots(
                            &reflection.vertexBindings(),
                            MTLBindingType::Texture,
                        );
                        let vertex_sampler_slots = collect_binding_slots(
                            &reflection.vertexBindings(),
                            MTLBindingType::Sampler,
                        );
                        let fragment_texture_slots = collect_binding_slots(
                            &reflection.fragmentBindings(),
                            MTLBindingType::Texture,
                        );
                        let fragment_sampler_slots = collect_binding_slots(
                            &reflection.fragmentBindings(),
                            MTLBindingType::Sampler,
                        );

                        Ok(PreparedRenderPipeline {
                            pipeline,
                            key_hash: archive_shard_hash,
                            color_formats: desc.color_formats.clone(),
                            depth_format: desc.depth_format,
                            sample_count: desc.sample_count,
                            vertex_buffer_slots,
                            fragment_buffer_slots,
                            vertex_texture_slots,
                            vertex_sampler_slots,
                            fragment_texture_slots,
                            fragment_sampler_slots,
                        })
                    })?;

                let arc = std::sync::Arc::new(prepared);
                let mut cache = self
                    .render_pipelines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = cache
                    .entry(key.clone())
                    .or_insert_with(|| std::sync::Arc::clone(&arc));
                Ok(std::sync::Arc::clone(entry))
            },
            super::SingleflightPoison::Recover,
        )?;
        Ok(prepared_arc)
    }

    /// Number of cached prepared render pipelines.
    #[must_use]
    pub fn prepared_pipeline_cache_len(&self) -> usize {
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Clear all cached prepared render pipelines.
    pub fn clear_prepared_pipeline_cache(&self) {
        self.render_pipelines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

}
