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

        let prepared = autoreleasepool(|_| -> Result<PreparedRenderPipeline, MetalError> {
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
                    attachment.setDestinationRGBBlendFactor(blend.destination_rgb.metal());
                    attachment.setRgbBlendOperation(blend.rgb_operation.metal());
                    attachment.setSourceAlphaBlendFactor(blend.source_alpha.metal());
                    attachment.setDestinationAlphaBlendFactor(blend.destination_alpha.metal());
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
                    descriptor.setStencilAttachmentPixelFormat(desc.depth_format.metal());
                }
            }

            let mut reflection: Option<Retained<MTLAutoreleasedRenderPipelineReflection>> = None;
            let pipeline = self
                .device
                .newRenderPipelineStateWithDescriptor_options_reflection_error(
                    &descriptor,
                    MTLPipelineOption::BindingInfo,
                    Some(&mut reflection),
                )
                .map_err(|error| {
                    MetalError::new(
                        "newRenderPipelineStateWithDescriptor",
                        error.localizedDescription().to_string(),
                    )
                })?;
            let reflection = reflection.ok_or_else(|| {
                MetalError::new(
                    "newRenderPipelineStateWithDescriptor",
                    "pipeline reflection was unavailable",
                )
            })?;
            verify_render_validation(&pipeline)?;

            let vertex_buffer_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Buffer);
            let fragment_buffer_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Buffer);
            let vertex_texture_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Texture);
            let vertex_sampler_slots =
                collect_binding_slots(&reflection.vertexBindings(), MTLBindingType::Sampler);
            let fragment_texture_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Texture);
            let fragment_sampler_slots =
                collect_binding_slots(&reflection.fragmentBindings(), MTLBindingType::Sampler);

            Ok(PreparedRenderPipeline {
                pipeline,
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
            .entry(key)
            .or_insert_with(|| std::sync::Arc::clone(&arc));
        Ok(std::sync::Arc::clone(entry))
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
