/// Apply per-attachment blend state to a render pipeline descriptor.
///
/// Independent blend is per attachment: attachment `i` takes
/// `attachments[i]` verbatim (write mask, blending flag, and the RGB
/// and alpha factors and operations). Alpha-to-coverage is never
/// enabled here: Metal takes it only from the descriptor's
/// `alphaToCoverageEnabled` flag, `PreparedBlendAttachment` carries
/// no such state, and guest alpha-to-coverage and logic-op pipelines
/// are rejected upstream before a prepared descriptor exists (Metal
/// has no logic-op API). The flag is set explicitly rather than
/// relying on the default.
fn apply_prepared_blend(
    descriptor: &MTLRenderPipelineDescriptor,
    color_formats: &[PreparedRenderTargetFormat],
    attachments: &[PreparedBlendAttachment],
) {
    debug_assert_eq!(attachments.len(), color_formats.len());
    descriptor.setAlphaToCoverageEnabled(false);
    for (index, format) in color_formats.iter().enumerate() {
        // SAFETY: color_formats.len() is validated to be in 1..=8 by the caller.
        let attachment = unsafe {
            descriptor
                .colorAttachments()
                .objectAtIndexedSubscript(index)
        };
        attachment.setPixelFormat(format.metal());
        let blend_cfg = attachments[index];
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
}

/// Upper bound on memoized prepared render pipelines per device.
///
/// Apple documents pipeline-state creation as expensive enough that
/// created states should be reused (`MTLDevice`: pipeline states store
/// configurations "which can be expensive to create — so that you can
/// reuse them"), and the synchronous creation API plus reflection can
/// require significant memory (`Pipeline state creation`). The
/// cross-run `MTLBinaryArchive` path in the compile below only reduces
/// creation cost; an identical repeat prepare still pays archive
/// lookup and creation. So `prepare_render_pipeline` memoizes by exact
/// `PreparedPipelineKey` identity (full MSL text, both entries, color
/// formats, depth format, sample count, and attachments with empty
/// attachments normalized to defaults -- never a hash-only or
/// source-normalized match) and returns the one shared
/// `Arc<PreparedRenderPipeline>`.
///
/// The bound caps what retention costs: each entry keeps a full copy of
/// its MSL (validated to at most 64 KiB) plus its driver pipeline
/// state, so an unbounded map grows without limit on a run preparing
/// tens of thousands of distinct pipelines. At the bound, inserting a
/// new key first evicts one existing entry (see
/// `evict_one_prepared_pipeline`); eviction is correctness-neutral --
/// callers holding the evicted `Arc` keep their pipeline, and a later
/// prepare of the evicted key simply recompiles it exactly.
const MAX_CACHED_PREPARED_PIPELINES: usize = 512;

/// Drop one entry from a full prepared-pipeline cache. Prefers an entry
/// whose only strong reference is the cache itself (dropping it frees
/// the pipeline state immediately); if every entry is also held by a
/// caller, drops an arbitrary one (the caller keeps the pipeline alive
/// through its own `Arc`). The caller holds the cache lock.
fn evict_one_prepared_pipeline(
    cache: &mut std::collections::HashMap<
        PreparedPipelineKey,
        std::sync::Arc<PreparedRenderPipeline>,
    >,
) {
    let victim = cache
        .iter()
        .find(|(_, pipeline)| std::sync::Arc::strong_count(pipeline) == 1)
        .map(|(key, _)| key.clone())
        .or_else(|| cache.keys().next().cloned());
    if let Some(victim) = victim {
        cache.remove(&victim);
    }
}

impl NativeCompute {
    /// Compile MSL, resolve entry points, build an `MTLRenderPipelineState` with
    /// reflection, and cache it by full pipeline state identity.
    ///
    /// An identical prepare (exact `PreparedPipelineKey` match) reuses
    /// the cached pipeline state without recompiling MSL, searching
    /// binary archives, or calling Metal creation; concurrent identical
    /// prepares share one singleflight build. The cache is bounded by
    /// [`MAX_CACHED_PREPARED_PIPELINES`]; a miss past the bound evicts
    /// one entry rather than growing it.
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
        let entries_ref = [desc.entries[0].as_str(), desc.entries[1].as_str()];
        // Cheap length/entry validation runs before the key clone below
        // so an oversized source is rejected without copying it.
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

        // Cache miss: only now pay the device sample-count query. A hit
        // above implies this exact sample count was supported when its
        // pipeline was built on this same device, so re-querying it
        // could only repeat the same answer.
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

        // Singleflight cache misses on this key: one leader builds the
        // pipeline (holding no cache lock) and inserts it into
        // `render_pipelines` before publishing, so followers share that one
        // build instead of compiling duplicates and discarding the losers.
        // Different keys build in parallel.
        let (prepared_arc, _leader) = super::singleflight(
            &self.render_pipeline_in_flight,
            key.clone(),
            move || -> Result<std::sync::Arc<PreparedRenderPipeline>, MetalError> {
                // Re-check the cache before compiling: a caller that
                // missed the fast path above can register as leader
                // after a concurrent build for this key already
                // inserted its pipeline and left the in-flight registry,
                // and must reuse that build instead of compiling a
                // duplicate and discarding it.
                {
                    let cache = self
                        .render_pipelines
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(hit) = cache.get(&key) {
                        return Ok(std::sync::Arc::clone(hit));
                    }
                }
                // Instruments interval for this leader build (see
                // `crate::archive::SignpostInterval`): spans MSL compile,
                // descriptor setup, pipeline creation, and reflection
                // collection, and is dropped on every exit path below.
                // Leaders for different keys build in parallel, so the
                // interval id is generated, not exclusive.
                let _signpost = crate::archive::SignpostInterval::begin(c"pipeline_compile");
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

                        apply_prepared_blend(&descriptor, &desc.color_formats, &key.attachments);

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

                        // Binary-archive trace (XENORA_BINARY_ARCHIVE_TRACE=1):
                        // this interval starts just before Metal creation
                        // and is dropped just after harvest/autosave, so
                        // it spans exactly the archive-guard-held section.
                        // Nested add_render/serialize_to_url intervals on
                        // this thread are expected; any such interval from
                        // another thread overlapping this one would mean the
                        // guard was not held across creation.
                        let mut archive_trace = crate::archive::BinaryArchiveTraceGuard::begin(
                            "render_create",
                            archive_guard
                                .as_ref()
                                .map(|guard| crate::archive::archive_trace_identities(&guard[..]))
                                .unwrap_or_else(|| "-".to_string()),
                            format!(
                                "attached={} harvest_shard={:?}",
                                archive_guard.as_ref().map_or(0, |guard| guard.len()),
                                harvest_shard
                            ),
                        );
                        let mut reflection: Option<
                            Retained<MTLAutoreleasedRenderPipelineReflection>,
                        > = None;
                        let created_pipeline = self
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
                            });
                        if created_pipeline.is_err() {
                            archive_trace.set_outcome("err");
                        }
                        let pipeline = created_pipeline?;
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
                        archive_trace.set_outcome("ok");
                        drop(archive_trace);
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
                // Bounded insertion, atomic under this one lock hold:
                // reuse a racing build if one landed, otherwise evict
                // one entry when full (the key being inserted is
                // absent, checked just above, so eviction cannot drop
                // it), then insert. `key` moves into the cache for the
                // vacant entry; the returned `Arc` is cloned either
                // way, so followers and this caller share the one
                // built pipeline state.
                if let Some(hit) = cache.get(&key) {
                    return Ok(std::sync::Arc::clone(hit));
                }
                if cache.len() >= MAX_CACHED_PREPARED_PIPELINES {
                    evict_one_prepared_pipeline(&mut cache);
                }
                Ok(std::sync::Arc::clone(
                    cache.entry(key).or_insert(arc),
                ))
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

#[cfg(test)]
mod prepared_blend_tests {
    use super::*;

    #[test]
    fn prepared_blend_applies_independent_state_per_target() {
        autoreleasepool(|_| {
            let descriptor = MTLRenderPipelineDescriptor::new();
            let formats = [
                PreparedRenderTargetFormat::Rgba8Unorm,
                PreparedRenderTargetFormat::Bgra8Unorm,
            ];
            let attachments = [
                PreparedBlendAttachment {
                    blend: Some(BlendState {
                        source_rgb: BlendFactor::SourceAlpha,
                        destination_rgb: BlendFactor::OneMinusSourceAlpha,
                        rgb_operation: BlendOperation::Add,
                        source_alpha: BlendFactor::One,
                        destination_alpha: BlendFactor::Zero,
                        alpha_operation: BlendOperation::Add,
                    }),
                    write_mask: ColorWriteMask {
                        red: true,
                        green: true,
                        blue: true,
                        alpha: false,
                    },
                },
                PreparedBlendAttachment {
                    blend: None,
                    write_mask: ColorWriteMask {
                        red: false,
                        green: false,
                        blue: false,
                        alpha: true,
                    },
                },
            ];
            apply_prepared_blend(&descriptor, &formats, &attachments);

            // SAFETY: indices 0 and 1 are within the descriptor's 8 attachments.
            let att0 = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            let att1 = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(1) };
            assert_eq!(att0.pixelFormat(), MTLPixelFormat::RGBA8Unorm);
            assert!(att0.isBlendingEnabled());
            assert_eq!(
                att0.writeMask(),
                MTLColorWriteMask::Red | MTLColorWriteMask::Green | MTLColorWriteMask::Blue
            );
            assert_eq!(att0.sourceRGBBlendFactor(), MTLBlendFactor::SourceAlpha);
            assert_eq!(
                att0.destinationRGBBlendFactor(),
                MTLBlendFactor::OneMinusSourceAlpha
            );
            assert_eq!(att0.rgbBlendOperation(), MTLBlendOperation::Add);
            assert_eq!(att0.sourceAlphaBlendFactor(), MTLBlendFactor::One);
            assert_eq!(att0.destinationAlphaBlendFactor(), MTLBlendFactor::Zero);
            assert_eq!(att0.alphaBlendOperation(), MTLBlendOperation::Add);

            assert_eq!(att1.pixelFormat(), MTLPixelFormat::BGRA8Unorm);
            assert!(!att1.isBlendingEnabled());
            assert_eq!(att1.writeMask(), MTLColorWriteMask::Alpha);
        });
    }

    #[test]
    fn prepared_blend_never_enables_alpha_to_coverage() {
        autoreleasepool(|_| {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setAlphaToCoverageEnabled(true);
            apply_prepared_blend(
                &descriptor,
                &[PreparedRenderTargetFormat::Rgba8Unorm],
                &[PreparedBlendAttachment::default()],
            );
            assert!(!descriptor.isAlphaToCoverageEnabled());
        });
    }
}
