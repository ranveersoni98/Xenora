/// Whether a single-attachment prepared pipeline may draw through
/// `render_prepared_bindings_impl`.
///
/// The default (non-raw) wrapper is RGBA8-only because its callers expect
/// RGBA8 bytes back. Raw callers already accept native-format bytes. A
/// retained target is the third case: no bytes leave the texture, so the
/// binding requirement is not RGBA8 but exact format identity with the
/// target (see `retained_target_matches`), e.g. a BGRA8Unorm pipeline
/// (DXGI 87) rendering in place into a BGRA8Unorm token texture.
fn retained_target_format_allowed(
    raw_format: bool,
    format: PreparedRenderTargetFormat,
    target_texture_present: bool,
) -> bool {
    raw_format || target_texture_present || format == PreparedRenderTargetFormat::Rgba8Unorm
}

/// Exact-match predicate for an in-place retained render target: the
/// texture's pixel format must be the pipeline output format
/// (`format.metal()`, so Bgra8Unorm never aliases Rgba8Unorm and
/// Bgra8Srgb never aliases Bgra8Unorm — either would silently swap
/// channels or reinterpret sRGB), the extent must equal the draw
/// extent, and the texture must be single-sample like the pipeline.
fn retained_target_matches(
    format: PreparedRenderTargetFormat,
    texture_format: MTLPixelFormat,
    texture_extent: [usize; 2],
    texture_sample_count: usize,
    extent: [usize; 2],
) -> bool {
    format.metal() == texture_format && texture_extent == extent && texture_sample_count == 1
}

/// A freshly created Shared render target kept for reuse by a later
/// synchronous draw of the same format and extent.
///
/// A fresh attachment is fully overwritten on every draw (a clear load, or
/// a full-region `replaceRegion` upload followed by load), so recycling
/// the texture is invisible to callers. A texture only returns to the pool
/// after `finish()` has waited for GPU completion and any readback has
/// run, and entries are verified to belong to the current device, which
/// also prunes textures left behind by a previous device. The pool is
/// thread-local: draws are synchronous on the calling thread, so no other
/// thread can observe a pooled texture mid-draw.
struct PooledRenderTarget {
    format: MTLPixelFormat,
    width: usize,
    height: usize,
    bytes: usize,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

const MAX_POOLED_RENDER_TARGETS: usize = 8;
const MAX_POOLED_RENDER_TARGET_BYTES: usize = 128 * 1024 * 1024;

// Keep the newest suffix that fits alongside the returning target. Refuse
// oversized returns without displacing anything already cached.
fn target_pool_keep_count(
    newest_first: impl Iterator<Item = usize>,
    incoming: usize,
) -> Option<usize> {
    let mut remaining = MAX_POOLED_RENDER_TARGET_BYTES.checked_sub(incoming)?;
    Some(
        newest_first
            .take(MAX_POOLED_RENDER_TARGETS - 1)
            .take_while(|&bytes| {
                if bytes > remaining {
                    return false;
                }
                remaining -= bytes;
                true
            })
            .count(),
    )
}

thread_local! {
    static PREPARED_TARGET_POOL: std::cell::RefCell<Vec<PooledRenderTarget>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl NativeCompute {
    /// Scaled draw extent for opt-in render scaling (`XENORA_RENDER_SCALE`,
    /// parsed and gated in the CLI runner): `floor(extent * scale)` per axis,
    /// clamped to at least 1. Returns `None` when scaling is off — scale
    /// outside `[0.5, 1.0)`, non-finite, a zero axis, or a result identical to
    /// the full extent — so callers fall back to the unscaled extent
    /// byte-identically. Pure/no-GPU so the scaled case is unit-testable.
    /// The prepared draw below sets its viewport from the passed extent and
    /// requires a retained target of exactly that extent, so a caller that
    /// passes this extent and a matching scaled allocation gets viewport
    /// following the scaled extent with no scissor change.
    pub fn scaled_render_extent(extent: [usize; 2], scale: f32) -> Option<[usize; 2]> {
        if !scale.is_finite() || !(0.5..1.0).contains(&scale) || extent.contains(&0) {
            return None;
        }
        let scaled = |v: usize| ((v as f32 * scale).floor() as usize).max(1);
        let out = [scaled(extent[0]), scaled(extent[1])];
        (out != extent).then_some(out)
    }

    fn new_fresh_render_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, MetalError> {
        // SAFETY: dimensions are validated nonzero/bounded by the caller and `format` is a prepared-pipeline render-target format.
        let texture_descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            )
        };
        texture_descriptor.setStorageMode(MTLStorageMode::Shared);
        texture_descriptor.setUsage(MTLTextureUsage::RenderTarget);
        self.device
            .newTextureWithDescriptor(&texture_descriptor)
            .ok_or_else(|| {
                MetalError::new(
                    "newTextureWithDescriptor",
                    "render target allocation failed",
                )
            })
    }

    fn acquire_pooled_render_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        use objc2_metal::MTLResource as _;
        PREPARED_TARGET_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            pool.retain(|entry| {
                std::ptr::eq(
                    Retained::as_ptr(&entry.texture.device()),
                    Retained::as_ptr(&self.device),
                )
            });
            let index = pool.iter().position(|entry| {
                entry.format == format && entry.width == width && entry.height == height
            })?;
            Some(pool.remove(index).texture)
        })
    }

    fn release_pooled_render_target(
        &self,
        format: MTLPixelFormat,
        width: usize,
        height: usize,
        bytes: usize,
        texture: Retained<ProtocolObject<dyn MTLTexture>>,
    ) {
        PREPARED_TARGET_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if let Some(keep) =
                target_pool_keep_count(pool.iter().rev().map(|entry| entry.bytes), bytes)
            {
                let evict = pool.len() - keep;
                pool.drain(..evict);
                pool.push(PooledRenderTarget {
                    format,
                    width,
                    height,
                    bytes,
                    texture,
                });
            }
        });
    }

    // Preserve the original single-sampler API for existing callers.
    #[allow(clippy::too_many_arguments)]
    fn render_prepared_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
        fault_slot: Option<u8>,
        raw_format: bool,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
        blend_color: [f32; 4],
        target_texture: Option<&Retained<ProtocolObject<dyn MTLTexture>>>,
    ) -> Result<Vec<u8>, MetalError> {
        let mut textures = Vec::new();
        let mut samplers = Vec::new();
        if let Some((texture, sampler)) = sampled {
            // A legacy caller may supply a pair to a pipeline that uses only
            // one of the two objects. Do not bind unused objects.
            if prepared.fragment_texture_slots.contains(&0) {
                textures.push(MetalTextureBinding {
                    stage: MetalResourceStage::Fragment,
                    slot: 0,
                    texture,
                });
            }
            if prepared.fragment_sampler_slots.contains(&0) {
                samplers.push(MetalSamplerBinding {
                    stage: MetalResourceStage::Fragment,
                    slot: 0,
                    sampler,
                });
            }
        }
        self.render_prepared_bindings_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            indices,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial,
            &textures,
            &samplers,
            fault_slot,
            raw_format,
            depth,
            stencil,
            blend_color,
            target_texture,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_prepared_color_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        [width, height]: [usize; 2],
        attachments: &[PreparedColorAttachment<'_>],
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        raw_format: bool,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil_state: Option<([u32; 7], u32)>,
        blend_color: [f32; 4],
        pending: Option<&mut std::collections::VecDeque<PendingDraw>>,
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        validate_geometry_streams(vertex_buffers, constant_buffers)?;
        if let Some(slot) = fault_slot {
            if slot > MAX_GEOMETRY_SLOT
                || vertex_buffers
                    .iter()
                    .chain(constant_buffers)
                    .any(|s| s.slot == slot)
                || !prepared.vertex_buffer_slots.contains(&slot)
            {
                return Err(MetalError::new(
                    "V36 fault ABI",
                    "invalid reflected fault binding",
                ));
            }
        }
        let color_count = prepared.color_formats.len();
        if !(1..=8).contains(&color_count)
            || attachments.len() != color_count
            || ((depth.is_some()
                && prepared.depth_format != PreparedDepthFormat::Depth32FloatStencil8)
                || (depth.is_none() && prepared.depth_format != PreparedDepthFormat::None))
            || prepared.sample_count != 1
            || (color_count > 1 && pending.is_some())
            || attachments
                .iter()
                .zip(&prepared.color_formats)
                .any(|(attachment, format)| {
                    !retained_target_format_allowed(
                        raw_format,
                        *format,
                        attachment.retained.is_some(),
                    )
                })
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "unsupported attachment configuration",
            ));
        }
        if instance_count == 0 {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "instance_count must be nonzero",
            ));
        }
        if vertex_count == 0
            || vertex_count > MAX_GEOMETRY_VERTICES
            || !vertex_count.is_multiple_of(3)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "expected a nonzero triangle-list vertex count",
            ));
        }
        let limit = if fault_slot.is_some() || raw_format {
            4096usize * 4096
        } else {
            MAX_PIXELS
        }; // PHOENIX_V44_EXPLICIT_NATIVE
        let pixels = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= limit && width <= 4096 && height <= 4096)
            .ok_or_else(|| MetalError::new("render bounds", "unsupported render target extent"))?;
        // Per-attachment contract. Each attachment is independent: fresh
        // attachments may be seeded with native-format bytes, retained
        // targets must match format, extent and sample count exactly.
        for (attachment, format) in attachments.iter().zip(&prepared.color_formats) {
            let bpp = format.phoenix_v366_bpp();
            if let Some(existing) = attachment.initial
                && existing.len() != pixels * bpp
            {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    "initial_pixels length does not match viewport",
                ));
            }
            if let Some(target) = attachment.retained {
                if attachment.initial.is_some() {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "initial_pixels upload not allowed with in-place target",
                    ));
                }
                if !retained_target_matches(
                    *format,
                    target.pixelFormat(),
                    [target.width(), target.height()],
                    target.sampleCount(),
                    [width, height],
                ) {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "target format/extent mismatch",
                    ));
                }
            }
        }

        for &slot in &prepared.vertex_buffer_slots {
            let bound = vertex_buffers.iter().any(|s| s.slot == slot)
                || constant_buffers.iter().any(|s| s.slot == slot);
            if !bound && fault_slot != Some(slot) {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required vertex buffer binding at slot {slot}"),
                ));
            }
        }
        for &slot in &prepared.fragment_buffer_slots {
            let bound = constant_buffers.iter().any(|s| s.slot == slot);
            if !bound && fault_slot != Some(slot) {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required fragment constant buffer binding at slot {slot}"),
                ));
            }
        }
        for (stage, ts, ss) in [
            (
                MetalResourceStage::Vertex,
                &prepared.vertex_texture_slots,
                &prepared.vertex_sampler_slots,
            ),
            (
                MetalResourceStage::Fragment,
                &prepared.fragment_texture_slots,
                &prepared.fragment_sampler_slots,
            ),
        ] {
            phoenix_v374_slots(
                textures.iter().filter(|b| b.stage == stage).map(|b| b.slot),
                ts,
                "textures",
            )?;
            phoenix_v374_slots(
                samplers.iter().filter(|b| b.stage == stage).map(|b| b.slot),
                ss,
                "samplers",
            )?;
        }
        if stencil_state.is_some() && depth.is_none() {
            return Err(MetalError::new(
                "multi-resource binding",
                "stencil requires depth/stencil attachment",
            ));
        }
        // Error-path validation hoisted before any command buffer or
        // encoder exists (A3 #6): a rejected draw must not leave an
        // encoded-but-uncommitted command buffer behind. Buffer
        // allocation failures mid-encode remain possible; they drop the
        // uncommitted command buffer without executing it.
        if let Some((indices, index_count)) = index_buffer
            && (index_count == 0
                || !index_count.is_multiple_of(3)
                || indices.len() < index_count as usize)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "invalid index buffer count",
            ));
        }
        if let Some((token, _)) = depth {
            let tex = token.phoenix_v368_depth_texture()?;
            if tex.width() != width || tex.height() != height {
                return Err(MetalError::new("V36.8 DSV", "extent mismatch"));
            }
        }
        // Validation passed: this draw will encode with `prepared`, so
        // record its key hash in the drawn manifest when one is enabled.
        // No-op when no manifest is enabled.
        self.record_drawn_pipeline(prepared.key_hash());

        // Only a synchronous draw (no pending queue) may reuse pooled
        // fresh targets: its completion is waited on below before the
        // texture can return to the pool or be read back.
        let synchronous = pending.is_none();
        autoreleasepool(|_| {
            // Create or adopt every color attachment. Retained targets were
            // matched against their prepared format and the draw extent
            // before encoding, so they are used as-is.
            struct ColorSlot {
                texture: Retained<ProtocolObject<dyn MTLTexture>>,
                format: MTLPixelFormat,
                retained: bool,
                bpp: usize,
            }
            let mut colors = Vec::with_capacity(attachments.len());
            for (attachment, format) in attachments.iter().zip(&prepared.color_formats) {
                let texture = if let Some(target) = attachment.retained {
                    target.clone()
                } else if synchronous {
                    match self.acquire_pooled_render_target(format.metal(), width, height) {
                        Some(texture) => texture,
                        None => self.new_fresh_render_target(format.metal(), width, height)?,
                    }
                } else {
                    self.new_fresh_render_target(format.metal(), width, height)?
                };
                colors.push(ColorSlot {
                    texture,
                    format: format.metal(),
                    retained: attachment.retained.is_some(),
                    bpp: format.phoenix_v366_bpp(),
                });
            }

            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            for (index, (slot, attachment)) in colors.iter().zip(attachments).enumerate() {
                let [red, green, blue, alpha] =
                    attachment.clear.map(|value| f64::from(value) / 255.0);
                // SAFETY: index is below the prepared color-format count (1..=8)
                // and MTLRenderPassDescriptor always has eight color attachments.
                let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(index) };
                color.setTexture(Some(&slot.texture));
                if slot.retained {
                    // `initial_pixels` with a retained target was rejected
                    // during validation; load preserves prior contents.
                    color.setLoadAction(MTLLoadAction::Load);
                } else if let Some(existing) = attachment.initial {
                    let region = MTLRegion {
                        origin: MTLOrigin { x: 0, y: 0, z: 0 },
                        size: MTLSize {
                            width,
                            height,
                            depth: 1,
                        },
                    };
                    // SAFETY: existing has length width * height * bpp (checked above) and the fresh texture is this format, Shared.
                    unsafe {
                        slot.texture
                            .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                region,
                                0,
                                NonNull::new(existing.as_ptr().cast_mut().cast())
                                    .expect("non-null pixels"),
                                width * slot.bpp,
                            );
                    }
                    color.setLoadAction(MTLLoadAction::Load);
                } else {
                    color.setLoadAction(MTLLoadAction::Clear);
                    color.setClearColor(MTLClearColor {
                        red,
                        green,
                        blue,
                        alpha,
                    });
                }
                color.setStoreAction(MTLStoreAction::Store);
            }
            let zstate = if let Some((token, state)) = depth {
                let tex = token.phoenix_v368_depth_texture()?;
                if tex.width() != width || tex.height() != height {
                    return Err(MetalError::new("V36.8 DSV", "extent mismatch"));
                }
                let z = pass.depthAttachment();
                z.setTexture(Some(tex));
                z.setLoadAction(MTLLoadAction::Load);
                z.setStoreAction(MTLStoreAction::Store);
                let stencil = pass.stencilAttachment();
                stencil.setTexture(Some(tex));
                stencil.setLoadAction(MTLLoadAction::Load);
                stencil.setStoreAction(MTLStoreAction::Store);
                Some(if let Some((stencil, _)) = stencil_state {
                    self.phoenix_v371_depth_state(state, stencil)?
                } else {
                    self.depth_state(state)?
                })
            } else {
                None
            };

            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "encoder creation failed",
                    )
                })?;
            encoder.setRenderPipelineState(&prepared.pipeline);
            encoder.setBlendColorRed_green_blue_alpha(
                blend_color[0],
                blend_color[1],
                blend_color[2],
                blend_color[3],
            );
            if let Some(z) = zstate.as_ref() {
                encoder.setDepthStencilState(Some(z));
                if let Some((_, reference)) = stencil_state {
                    encoder.setStencilReferenceValue(reference & 255);
                }
            }
            encoder.setViewport(MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: width as f64,
                height: height as f64,
                znear: 0.0,
                zfar: 1.0,
            });

            let fault_buffer = if let Some(slot) = fault_slot {
                let buffer = self.new_buffer(&[0u32])?;
                // SAFETY: slot is validated and storage is retained through completion.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, usize::from(slot));
                    encoder.setFragmentBuffer_offset_atIndex(Some(&buffer), 0, usize::from(slot));
                }
                Some(buffer)
            } else {
                None
            };
            let mut retained_buffers = Vec::new();
            for stream in vertex_buffers {
                if (1..=4096).contains(&stream.bytes.len()) {
                    let ptr = NonNull::from(stream.bytes).cast();
                    let slot = usize::from(stream.slot);
                    // SAFETY: the slot was validated above. Metal copies the
                    // nonempty inline slice before the binding call returns.
                    unsafe {
                        encoder.setVertexBytes_length_atIndex(ptr, stream.bytes.len(), slot);
                    }
                    continue;
                }
                let buffer = self.new_stream_buffer(stream.bytes)?;
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                retained_buffers.push(buffer);
            }
            for stream in constant_buffers {
                if (1..=4096).contains(&stream.bytes.len()) {
                    let ptr = NonNull::from(stream.bytes).cast();
                    let slot = usize::from(stream.slot);
                    // SAFETY: the slot was validated above. Metal copies the
                    // nonempty inline slice before the binding call returns.
                    unsafe {
                        encoder.setVertexBytes_length_atIndex(ptr, stream.bytes.len(), slot);
                        encoder.setFragmentBytes_length_atIndex(ptr, stream.bytes.len(), slot);
                    }
                    continue;
                }
                let buffer = self.new_stream_buffer(stream.bytes)?;
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setVertexBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                // SAFETY: stream.slot <= MAX_GEOMETRY_SLOT.
                unsafe {
                    encoder.setFragmentBuffer_offset_atIndex(
                        Some(&buffer),
                        0,
                        usize::from(stream.slot),
                    )
                };
                retained_buffers.push(buffer);
            }
            // SAFETY: every binding matches a unique reflected slot. The
            // caller retains texture and sampler objects through completion.
            unsafe {
                for b in textures {
                    match b.stage {
                        MetalResourceStage::Vertex => encoder
                            .setVertexTexture_atIndex(Some(b.texture.raw()), usize::from(b.slot)),
                        MetalResourceStage::Fragment => encoder
                            .setFragmentTexture_atIndex(Some(b.texture.raw()), usize::from(b.slot)),
                    }
                }
                for b in samplers {
                    match b.stage {
                        MetalResourceStage::Vertex => encoder.setVertexSamplerState_atIndex(
                            Some(b.sampler.raw()),
                            usize::from(b.slot),
                        ),
                        MetalResourceStage::Fragment => encoder.setFragmentSamplerState_atIndex(
                            Some(b.sampler.raw()),
                            usize::from(b.slot),
                        ),
                    }
                }
            }

            if let Some((indices, index_count)) = index_buffer {
                // Count/length were validated before command-buffer creation.
                let ib = self.new_buffer(&indices[..index_count as usize])?;
                // SAFETY: index buffer is validated to hold at least index_count u32 indices.
                unsafe {
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount(
                        MTLPrimitiveType::Triangle,
                        index_count as usize,
                        MTLIndexType::UInt32,
                        &ib,
                        0,
                        instance_count as usize,
                    );
                }
                retained_buffers.push(ib);
            } else {
                // SAFETY: vertex_count is a nonzero multiple of 3 and instance_count > 0.
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        vertex_count as usize,
                        instance_count as usize,
                    );
                }
            }
            encoder.endEncoding();
            static PROFILE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let start = PROFILE
                .get_or_init(|| std::env::var_os("XENORA_PROFILE_DRAWS").is_some_and(|v| v == "1"))
                .then(Instant::now);
            // commandBuffer() retains all bound resources through GPU
            // completion. Keep the fault word separately for host inspection.
            command.commit();
            let draw = PendingDraw {
                command,
                fault: fault_buffer,
                started: start,
                extent: [width, height],
                target: colors
                    .first()
                    .filter(|slot| slot.retained)
                    .map(|slot| slot.texture.clone()),
            };
            if let Some(queue) = pending {
                queue.push_back(draw);
                return Ok(Vec::new());
            }
            draw.finish()?;
            drop(retained_buffers);

            // In-place retained targets already hold the draw; their
            // entries are empty because the completed draw lives in the
            // caller's texture (also required for Private-storage tokens,
            // which cannot be read with `getBytes`). Fresh attachments are
            // read back in their native pixel format.
            let mut out = Vec::with_capacity(colors.len());
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            for slot in &colors {
                if slot.retained {
                    out.push(Vec::new());
                    continue;
                }
                // Read into uninitialized capacity: `getBytes` below writes
                // every byte of the `width*height` region at
                // `bytesPerRow == width*bpp`, so the buffer never needs the
                // zero-fill `vec![0u8; ..]` would pay for first.
                let byte_len = pixels * slot.bpp;
                let mut bytes = Vec::with_capacity(byte_len);
                let spare = &mut bytes.spare_capacity_mut()[..byte_len];
                // SAFETY: spare has byte_len writable slots and the fresh texture is this format, Shared.
                unsafe {
                    slot.texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                        NonNull::new(spare.as_mut_ptr().cast()).expect("non-null pixel buffer"),
                        width * slot.bpp,
                        region,
                        0,
                    );
                }
                // SAFETY: getBytes initialized all byte_len bytes above.
                unsafe { bytes.set_len(byte_len) };
                out.push(bytes);
            }
            // The draw has completed and readback is done, so fresh
            // textures are idle and may be recycled by the next
            // synchronous draw instead of being freed and reallocated.
            if synchronous && colors.iter().any(|slot| !slot.retained) {
                // The reading already includes the returning textures.
                // Under pressure release idle entries and skip this return.
                if self.allocated_reading().bytes_over_target(0, 0) != 0 {
                    PREPARED_TARGET_POOL.with(|pool| pool.borrow_mut().clear());
                    return Ok(out);
                }
                for slot in colors {
                    if !slot.retained {
                        self.release_pooled_render_target(
                            slot.format,
                            width,
                            height,
                            pixels * slot.bpp,
                            slot.texture,
                        );
                    }
                }
            }
            Ok(out)
        })
    }

    /// Single-attachment draw. Preserves the original one-target API and its
    /// RGBA8/raw/retained admission rules on top of the multi-attachment path.
    #[allow(clippy::too_many_arguments)]
    fn render_prepared_bindings_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        raw_format: bool,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil_state: Option<([u32; 7], u32)>,
        blend_color: [f32; 4],
        target_texture: Option<&Retained<ProtocolObject<dyn MTLTexture>>>,
        pending: Option<&mut std::collections::VecDeque<PendingDraw>>,
    ) -> Result<Vec<u8>, MetalError> {
        let attachments = [PreparedColorAttachment {
            clear,
            initial: initial_pixels,
            retained: target_texture,
        }];
        let mut out = self.render_prepared_color_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            index_buffer,
            vertex_count,
            instance_count,
            extent,
            &attachments,
            textures,
            samplers,
            fault_slot,
            raw_format,
            depth,
            stencil_state,
            blend_color,
            pending,
        )?;
        Ok(out.pop().unwrap_or_default())
    }
}

#[cfg(test)]
mod retained_target_tests {
    use super::*;

    #[test]
    fn target_pool_keeps_recent_entries_within_both_limits() {
        let cap = MAX_POOLED_RENDER_TARGET_BYTES;
        assert_eq!(
            target_pool_keep_count([2, 3, 1].into_iter(), cap - 4),
            Some(1)
        );
        assert_eq!(
            target_pool_keep_count([2, 3, 1].into_iter(), cap - 5),
            Some(2)
        );
        assert_eq!(target_pool_keep_count([1].into_iter(), cap), Some(0));
        assert_eq!(target_pool_keep_count([1].into_iter(), cap + 1), None);
        assert_eq!(
            target_pool_keep_count(std::iter::repeat(1), 1),
            Some(MAX_POOLED_RENDER_TARGETS - 1)
        );
    }

    #[test]
    fn retained_target_admits_non_rgba_but_absent_target_keeps_existing_gates() {
        use PreparedRenderTargetFormat as F;
        // DXGI 87 is the BGRA token format used by the retained path.
        assert_eq!(F::from_dxgi(87), Some(F::Bgra8Unorm));
        // In-place retained: format is binding identity, not RGBA-only.
        assert!(retained_target_format_allowed(false, F::Bgra8Unorm, true));
        assert!(retained_target_format_allowed(false, F::Rgba16Float, true));
        assert!(retained_target_format_allowed(false, F::R8Unorm, true));
        // No retained target: pre-existing behavior is preserved — the
        // default wrapper stays RGBA8-only and raw stays native-format.
        assert!(!retained_target_format_allowed(false, F::Bgra8Unorm, false));
        assert!(retained_target_format_allowed(false, F::Rgba8Unorm, false));
        assert!(retained_target_format_allowed(true, F::Bgra8Unorm, false));
    }

    #[test]
    fn retained_target_match_requires_exact_format_extent_and_single_sample() {
        use PreparedRenderTargetFormat as F;
        let extent = [640, 480];
        // BGRA pipeline into a BGRA token of the same extent: exact.
        assert!(retained_target_matches(
            F::Bgra8Unorm,
            MTLPixelFormat::BGRA8Unorm,
            extent,
            1,
            extent,
        ));
        // Channel-swap traps: BGRA output into an RGBA token (or the
        // reverse) must never be accepted as a match.
        assert!(!retained_target_matches(
            F::Bgra8Unorm,
            MTLPixelFormat::RGBA8Unorm,
            extent,
            1,
            extent,
        ));
        assert!(!retained_target_matches(
            F::Rgba8Unorm,
            MTLPixelFormat::BGRA8Unorm,
            extent,
            1,
            extent,
        ));
        // sRGB is a different encoding, not an alias of the linear format.
        assert!(!retained_target_matches(
            F::Bgra8Srgb,
            MTLPixelFormat::BGRA8Unorm,
            extent,
            1,
            extent,
        ));
        assert!(retained_target_matches(
            F::Bgra8Srgb,
            MTLPixelFormat::BGRA8Unorm_sRGB,
            extent,
            1,
            extent,
        ));
        // Extent and sample count are part of the identity too.
        assert!(!retained_target_matches(
            F::Bgra8Unorm,
            MTLPixelFormat::BGRA8Unorm,
            [639, 480],
            1,
            extent,
        ));
        assert!(!retained_target_matches(
            F::Bgra8Unorm,
            MTLPixelFormat::BGRA8Unorm,
            [640, 479],
            1,
            extent,
        ));
        assert!(!retained_target_matches(
            F::Bgra8Unorm,
            MTLPixelFormat::BGRA8Unorm,
            extent,
            4,
            extent,
        ));
    }

    #[test]
    fn scaled_render_extent_scales_and_refuses_off_or_noop_cases() {
        // In-range scales floor per axis (1920x1080 at 0.75 / 0.5).
        assert_eq!(
            NativeCompute::scaled_render_extent([1920, 1080], 0.75),
            Some([1440, 810])
        );
        assert_eq!(
            NativeCompute::scaled_render_extent([1920, 1080], 0.5),
            Some([960, 540])
        );
        // Odd extents floor, never round up past the full extent.
        assert_eq!(
            NativeCompute::scaled_render_extent([1279, 719], 0.5),
            Some([639, 359])
        );
        // Off: below range, at/above 1.0, and non-finite scales.
        assert_eq!(
            NativeCompute::scaled_render_extent([1920, 1080], 0.49),
            None
        );
        assert_eq!(NativeCompute::scaled_render_extent([1920, 1080], 1.0), None);
        assert_eq!(NativeCompute::scaled_render_extent([1920, 1080], 1.5), None);
        assert_eq!(
            NativeCompute::scaled_render_extent([1920, 1080], f32::NAN),
            None
        );
        assert_eq!(
            NativeCompute::scaled_render_extent([1920, 1080], f32::INFINITY),
            None
        );
        // Zero axes and no-op results (1x1 cannot shrink) refuse scaling.
        assert_eq!(NativeCompute::scaled_render_extent([0, 1080], 0.5), None);
        assert_eq!(NativeCompute::scaled_render_extent([1920, 0], 0.5), None);
        assert_eq!(NativeCompute::scaled_render_extent([1, 1], 0.5), None);
    }
}

// ---------------------------------------------------------------------------
// Prepared batch draws with opt-in parallel encoding
// (`crate::parallel_encode`, gate `XENORA_PARALLEL_ENCODE=1`).
//
// `render_prepared_batch` below is the batch counterpart of
// `render_with_prepared_color_targets` (raw-format semantics, no fault
// slot): it exists so many consecutive draws into the *same* retained
// attachment set can share one command buffer — and, when the env gate
// is on and the planner accepts the batch, one
// `MTLParallelRenderCommandEncoder` encoded across segment threads —
// instead of one command buffer, one commit, and one host wait per
// draw. Every ineligible draw (gate off, below threshold, fresh or
// seeded attachments, mixed pass identity, order-sensitive attestation)
// runs the exact pre-existing single-draw implementation unchanged.
// ---------------------------------------------------------------------------

/// One draw in a [`NativeCompute::render_prepared_batch`] call. Field for
/// field this mirrors one `render_with_prepared_color_targets` call
/// (that wrapper's `raw_format = true`, `fault_slot = None`, no pending
/// queue), plus the parallel-encoding attestation:
///
/// * `order_sensitive` must be `true` unless the caller has proven this
///   draw's result cannot change if Metal schedules it in a different
///   child encoder segment than its neighbours (no order-dependent
///   blending, no feedback into the target it writes, no
///   order-dependent clear). With `true` (the safe default) the batch
///   planner keeps the draw on the serial path.
pub struct PreparedBatchDraw<'a> {
    pub prepared: &'a PreparedRenderPipeline,
    pub vertex_buffers: &'a [MetalBufferStream<'a>],
    pub constants: &'a [MetalBufferStream<'a>],
    pub indices: Option<(&'a [u32], u32)>,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub extent: [usize; 2],
    pub attachments: &'a [PreparedColorAttachment<'a>],
    pub textures: &'a [MetalTextureBinding<'a>],
    pub samplers: &'a [MetalSamplerBinding<'a>],
    pub depth: Option<(&'a crate::resources::PhoenixV16Msaa, DepthState)>,
    pub stencil: Option<([u32; 7], u32)>,
    pub blend_color: [f32; 4],
    pub order_sensitive: bool,
}

/// Identity of the render pass one batch draw belongs to: the retained
/// attachment textures (in order), the extent, the depth token, and the
/// load/store shape. One parallel encoder encodes exactly one pass, so
/// only consecutive draws with equal keys may share one.
#[derive(Clone, Debug, Eq, PartialEq)]
struct BatchPassKey {
    color_identities: Vec<u64>,
    extent: [usize; 2],
    depth_identity: u64,
    /// 1 = every attachment retained with no initial seed (Load/Store);
    /// 0 = anything else (fresh or seeded attachments are never grouped).
    load_store_tag: u8,
    groupable: bool,
}

/// Stable identity key for a Metal protocol object (pointer identity;
/// only ever compared for equality within one batch call).
fn batch_object_key<T: ?Sized>(object: &ProtocolObject<T>) -> u64 {
    (object as *const ProtocolObject<T> as *const () as usize) as u64
}

fn batch_pass_key(draw: &PreparedBatchDraw<'_>) -> BatchPassKey {
    let groupable = !draw.attachments.is_empty()
        && draw
            .attachments
            .iter()
            .all(|attachment| attachment.retained.is_some() && attachment.initial.is_none());
    BatchPassKey {
        color_identities: draw
            .attachments
            .iter()
            .map(|attachment| {
                attachment
                    .retained
                    .map_or(0, |texture| batch_object_key(texture))
            })
            .collect(),
        extent: draw.extent,
        depth_identity: draw.depth.map_or(0, |(token, _)| {
            std::ptr::from_ref(token) as *const () as usize as u64
        }),
        load_store_tag: u8::from(groupable),
        groupable,
    }
}

/// FNV-1a hash of a [`BatchPassKey`], used as the snapshots' `pass_key`.
fn batch_pass_key_hash(key: &BatchPassKey) -> u64 {
    let mut color_bytes = Vec::with_capacity(key.color_identities.len() * 8);
    for identity in &key.color_identities {
        color_bytes.extend_from_slice(&identity.to_le_bytes());
    }
    let extent_bytes: Vec<u8> = key
        .extent
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    crate::archive::fnv1a_64(&[
        &color_bytes,
        &extent_bytes,
        &key.depth_identity.to_le_bytes(),
        &[key.load_store_tag],
    ])
}

/// Partition `keys` into maximal runs of consecutive equal, groupable
/// keys. Ungroupable draws always form runs of one (the serial path).
/// Pure: unit-tested without Metal objects.
fn consecutive_group_ranges(keys: &[BatchPassKey]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < keys.len() {
        let mut end = start + 1;
        if keys[start].groupable {
            while end < keys.len() && keys[end] == keys[start] {
                end += 1;
            }
        }
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// How one consecutive same-pass group is encoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BatchGroupMode {
    /// One command buffer, one serial render encoder, one commit and one
    /// completion wait for the whole group (the default).
    SerialBatch,
    /// One command buffer and one wait, encoded across the planner's child
    /// encoders of one `MTLParallelRenderCommandEncoder` (env-gated).
    Parallel,
    /// The pre-existing per-draw implementation, one call per draw
    /// (ungroupable attachments only).
    PerDraw,
}

/// Decide how one consecutive group is encoded. Pure so the default-on
/// serial batching decision is unit-tested without Metal objects: every
/// groupable group takes exactly one command buffer and one wait, whether
/// the parallel planner accepts it or not.
fn batch_group_mode(groupable: bool, parallel_plan_accepted: bool) -> BatchGroupMode {
    if !groupable {
        BatchGroupMode::PerDraw
    } else if parallel_plan_accepted {
        BatchGroupMode::Parallel
    } else {
        BatchGroupMode::SerialBatch
    }
}

/// Depth/stencil identity for a snapshot (record only; replay resolves
/// the object from the draw spec's resolved state).
fn batch_depth_state_key(draw: &PreparedBatchDraw<'_>) -> Option<u64> {
    let (_, state) = draw.depth?;
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    state.hash(&mut hasher);
    if let Some((stencil, _)) = draw.stencil {
        stencil.hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// Capture one batch draw as an owned [`crate::parallel_encode::DrawSnapshot`].
/// Buffer bytes are copied; constant streams land in both stage lists,
/// mirroring the serial path, which binds constants to vertex *and*
/// fragment. Scissor is always `None` because the serial prepared path
/// never sets one (the loader applies scissor CPU-side today).
fn capture_batch_snapshot(
    seq: u64,
    pass_key: u64,
    draw: &PreparedBatchDraw<'_>,
) -> crate::parallel_encode::DrawSnapshot {
    use crate::parallel_encode::{
        DrawKindSnapshot, DrawSnapshot, SamplerBindingSnapshot, SnapshotStage,
        TextureBindingSnapshot,
    };
    let stage_of = |stage: MetalResourceStage| match stage {
        MetalResourceStage::Vertex => SnapshotStage::Vertex,
        MetalResourceStage::Fragment => SnapshotStage::Fragment,
    };
    // Prepared batches bind every constant to both stages. Capture it
    // once in the fragment list and replay it after vertex-only streams.
    let vertex_streams: Vec<(u8, &[u8])> = draw
        .vertex_buffers
        .iter()
        .map(|stream| (stream.slot, stream.bytes))
        .collect();
    let fragment_streams: Vec<(u8, &[u8])> = draw
        .constants
        .iter()
        .map(|stream| (stream.slot, stream.bytes))
        .collect();
    let draw_kind = match draw.indices {
        Some((indices, index_count)) => DrawKindSnapshot::Indexed {
            index_count,
            index_type_size: 4,
            index_buffer_key: indices.as_ptr() as u64,
            index_buffer_offset: 0,
            instance_count: draw.instance_count,
            base_vertex: 0,
            base_instance: 0,
        },
        None => DrawKindSnapshot::Primitives {
            vertex_start: 0,
            vertex_count: draw.vertex_count,
            instance_count: draw.instance_count,
            base_instance: 0,
        },
    };
    DrawSnapshot::capture(
        seq,
        pass_key,
        draw.prepared.key_hash(),
        [
            0.0,
            0.0,
            draw.extent[0] as f64,
            draw.extent[1] as f64,
            0.0,
            1.0,
        ],
        None,
        draw.blend_color,
        batch_depth_state_key(draw),
        draw.stencil.map(|(_, reference)| reference & 255),
        &vertex_streams,
        &fragment_streams,
        draw.textures
            .iter()
            .map(|binding| TextureBindingSnapshot {
                stage: stage_of(binding.stage),
                slot: binding.slot,
                key: batch_object_key(binding.texture.raw()),
            })
            .collect(),
        draw.samplers
            .iter()
            .map(|binding| SamplerBindingSnapshot {
                stage: stage_of(binding.stage),
                slot: binding.slot,
                key: batch_object_key(binding.sampler.raw()),
            })
            .collect(),
        draw_kind,
        draw.order_sensitive,
    )
}

/// A Metal object resolved on the calling thread and shared read-only
/// with segment threads for binding.
///
/// SAFETY: the wrapped objects (buffers, depth states, textures,
/// samplers) are immutable after creation and are only ever *bound* by
/// the segment threads — binding already-created objects and encoding
/// on distinct child encoders is the documented parallel-encoder usage;
/// encoder confinement itself is handled inside `encode_parallel_segments`.
struct SharedMetal<T: ?Sized>(Retained<ProtocolObject<T>>);

// SAFETY: see [`SharedMetal`].
unsafe impl<T: ?Sized> Send for SharedMetal<T> {}
// SAFETY: see [`SharedMetal`].
unsafe impl<T: ?Sized> Sync for SharedMetal<T> {}

impl<T: ?Sized> SharedMetal<T> {
    fn get(&self) -> &ProtocolObject<T> {
        &self.0
    }
}

/// Read-only shared reference handed to segment threads.
///
/// SAFETY: segment threads only *read* through this reference (bind
/// already-created objects, read snapshot/spec fields) for the duration
/// of `encode_parallel_segments`, which joins every segment thread
/// before returning and before the referenced group can drop. No
/// encoder object itself is ever shared this way.
struct SharedRef<'a, T: ?Sized>(&'a T);

// SAFETY: see [`SharedRef`].
unsafe impl<T: ?Sized> Send for SharedRef<'_, T> {}
// SAFETY: see [`SharedRef`].
unsafe impl<T: ?Sized> Sync for SharedRef<'_, T> {}

impl<T: ?Sized> SharedRef<'_, T> {
    fn get(&self) -> &T {
        self.0
    }
}

/// Per-draw objects pre-resolved on the calling thread, aligned 1:1 with
/// the draw's snapshot lists (`None` = inline-bytes binding, mirroring
/// the serial ≤4096-byte rule).
struct ResolvedBatchDraw {
    vertex_buffers: Vec<Option<SharedMetal<dyn MTLBuffer>>>,
    fragment_buffers: Vec<Option<SharedMetal<dyn MTLBuffer>>>,
    index_buffer: Option<SharedMetal<dyn MTLBuffer>>,
    depth_state: Option<SharedMetal<dyn MTLDepthStencilState>>,
    textures: Vec<SharedMetal<dyn MTLTexture>>,
    samplers: Vec<SharedMetal<dyn MTLSamplerState>>,
}

impl NativeCompute {
    /// Validate one batch draw with the same checks
    /// `render_prepared_color_impl` applies before encoding (raw-format
    /// variant: `fault_slot = None`, no pending queue). Mirrored checks
    /// must stay in sync with that function; the serial fallback path
    /// re-validates through the original implementation regardless.
    fn validate_batch_draw(&self, draw: &PreparedBatchDraw<'_>) -> Result<(), MetalError> {
        validate_geometry_streams(draw.vertex_buffers, draw.constants)?;
        let prepared = draw.prepared;
        let [width, height] = draw.extent;
        let color_count = prepared.color_formats.len();
        if !(1..=8).contains(&color_count)
            || draw.attachments.len() != color_count
            || ((draw.depth.is_some()
                && prepared.depth_format != PreparedDepthFormat::Depth32FloatStencil8)
                || (draw.depth.is_none() && prepared.depth_format != PreparedDepthFormat::None))
            || prepared.sample_count != 1
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "unsupported attachment configuration",
            ));
        }
        if draw.instance_count == 0 {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "instance_count must be nonzero",
            ));
        }
        if draw.vertex_count == 0
            || draw.vertex_count > MAX_GEOMETRY_VERTICES
            || !draw.vertex_count.is_multiple_of(3)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "expected a nonzero triangle-list vertex count",
            ));
        }
        let limit = 4096usize * 4096;
        let pixels = width
            .checked_mul(height)
            .filter(|&n| n > 0 && n <= limit && width <= 4096 && height <= 4096)
            .ok_or_else(|| MetalError::new("render bounds", "unsupported render target extent"))?;
        for (attachment, format) in draw.attachments.iter().zip(&prepared.color_formats) {
            let bpp = format.phoenix_v366_bpp();
            if let Some(existing) = attachment.initial
                && existing.len() != pixels * bpp
            {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    "initial_pixels length does not match viewport",
                ));
            }
            if let Some(target) = attachment.retained {
                if attachment.initial.is_some() {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "initial_pixels upload not allowed with in-place target",
                    ));
                }
                if !retained_target_matches(
                    *format,
                    target.pixelFormat(),
                    [target.width(), target.height()],
                    target.sampleCount(),
                    draw.extent,
                ) {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "target format/extent mismatch",
                    ));
                }
            }
        }
        for &slot in &prepared.vertex_buffer_slots {
            let bound = draw.vertex_buffers.iter().any(|s| s.slot == slot)
                || draw.constants.iter().any(|s| s.slot == slot);
            if !bound {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required vertex buffer binding at slot {slot}"),
                ));
            }
        }
        for &slot in &prepared.fragment_buffer_slots {
            if !draw.constants.iter().any(|s| s.slot == slot) {
                return Err(MetalError::new(
                    "render_with_prepared_pipeline",
                    format!("missing required fragment constant buffer binding at slot {slot}"),
                ));
            }
        }
        for (stage, ts, ss) in [
            (
                MetalResourceStage::Vertex,
                &prepared.vertex_texture_slots,
                &prepared.vertex_sampler_slots,
            ),
            (
                MetalResourceStage::Fragment,
                &prepared.fragment_texture_slots,
                &prepared.fragment_sampler_slots,
            ),
        ] {
            phoenix_v374_slots(
                draw.textures
                    .iter()
                    .filter(|b| b.stage == stage)
                    .map(|b| b.slot),
                ts,
                "textures",
            )?;
            phoenix_v374_slots(
                draw.samplers
                    .iter()
                    .filter(|b| b.stage == stage)
                    .map(|b| b.slot),
                ss,
                "samplers",
            )?;
        }
        if draw.stencil.is_some() && draw.depth.is_none() {
            return Err(MetalError::new(
                "multi-resource binding",
                "stencil requires depth/stencil attachment",
            ));
        }
        if let Some((indices, index_count)) = draw.indices
            && (index_count == 0
                || !index_count.is_multiple_of(3)
                || indices.len() < index_count as usize)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "invalid index buffer count",
            ));
        }
        if let Some((token, _)) = draw.depth {
            let tex = token.phoenix_v368_depth_texture()?;
            if tex.width() != width || tex.height() != height {
                return Err(MetalError::new("V36.8 DSV", "extent mismatch"));
            }
        }
        Ok(())
    }

    /// Resolve one draw's buffer/state objects on the calling thread so
    /// segment threads only bind immutable objects. Alignment with the
    /// snapshot lists is by construction (same iteration order).
    fn resolve_batch_draw(
        &self,
        draw: &PreparedBatchDraw<'_>,
        snapshot: &crate::parallel_encode::DrawSnapshot,
    ) -> Result<ResolvedBatchDraw, MetalError> {
        use objc2::Message;
        let resolve_streams = |streams: &[crate::parallel_encode::BufferBindingSnapshot]| {
            streams
                .iter()
                .map(|binding| {
                    if (1..=4096).contains(&binding.bytes.len()) {
                        Ok(None)
                    } else {
                        self.new_stream_buffer(&binding.bytes)
                            .map(|buffer| Some(SharedMetal(buffer)))
                    }
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let index_buffer = match snapshot.draw {
            crate::parallel_encode::DrawKindSnapshot::Indexed { index_count, .. } => {
                let (indices, _) = draw.indices.expect("indexed snapshot has indices");
                self.new_buffer(&indices[..index_count as usize])
                    .map(|buffer| Some(SharedMetal(buffer)))
            }
            crate::parallel_encode::DrawKindSnapshot::Primitives { .. } => Ok(None),
        }?;
        let depth_state = draw
            .depth
            .map(|(_, state)| match draw.stencil {
                Some((stencil, _)) => self.phoenix_v371_depth_state(state, stencil),
                None => self.depth_state(state),
            })
            .transpose()?
            .map(SharedMetal);
        Ok(ResolvedBatchDraw {
            vertex_buffers: resolve_streams(&snapshot.vertex_buffers)?,
            fragment_buffers: resolve_streams(&snapshot.fragment_buffers)?,
            index_buffer,
            depth_state,
            textures: draw
                .textures
                .iter()
                .map(|binding| SharedMetal(Message::retain(binding.texture.raw())))
                .collect(),
            samplers: draw
                .samplers
                .iter()
                .map(|binding| SharedMetal(Message::retain(binding.sampler.raw())))
                .collect(),
        })
    }

    /// Replay one snapshot on `encoder`, setting **all** per-draw state
    /// (the extracted body of the serial encode). The caller owns
    /// encoder lifetime; this never calls `endEncoding`.
    fn encode_batch_draw_on_encoder(
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        draw: &PreparedBatchDraw<'_>,
        snapshot: &crate::parallel_encode::DrawSnapshot,
        resolved: &ResolvedBatchDraw,
    ) {
        use crate::parallel_encode::{DrawKindSnapshot, SnapshotStage};
        encoder.setRenderPipelineState(&draw.prepared.pipeline);
        encoder.setBlendColorRed_green_blue_alpha(
            snapshot.blend_color[0],
            snapshot.blend_color[1],
            snapshot.blend_color[2],
            snapshot.blend_color[3],
        );
        if let Some(depth_state) = &resolved.depth_state {
            encoder.setDepthStencilState(Some(depth_state.get()));
            if let Some(reference) = snapshot.stencil_reference {
                encoder.setStencilReferenceValue(reference & 255);
            }
        }
        encoder.setViewport(MTLViewport {
            originX: snapshot.viewport[0],
            originY: snapshot.viewport[1],
            width: snapshot.viewport[2],
            height: snapshot.viewport[3],
            znear: snapshot.viewport[4],
            zfar: snapshot.viewport[5],
        });
        if let Some([x, y, width, height]) = snapshot.scissor {
            encoder.setScissorRect(objc2_metal::MTLScissorRect {
                x: x as usize,
                y: y as usize,
                width: width as usize,
                height: height as usize,
            });
        }
        // SAFETY: slots and byte lengths were validated by
        // `validate_batch_draw`; buffers/textures/samplers are retained
        // in `resolved` through command completion (the command buffer
        // retains everything bound). Snapshot byte slices outlive the
        // encode call (the parallel helper joins segment threads before
        // returning), and Metal copies inline bytes synchronously.
        unsafe {
            for (binding, buffer) in snapshot
                .vertex_buffers
                .iter()
                .zip(&resolved.vertex_buffers)
                .chain(
                    snapshot
                        .fragment_buffers
                        .iter()
                        .zip(&resolved.fragment_buffers),
                )
            {
                if (1..=4096).contains(&binding.bytes.len()) {
                    encoder.setVertexBytes_length_atIndex(
                        NonNull::from(&binding.bytes[..]).cast(),
                        binding.bytes.len(),
                        usize::from(binding.slot),
                    );
                } else {
                    encoder.setVertexBuffer_offset_atIndex(
                        buffer.as_ref().map(SharedMetal::get),
                        0,
                        usize::from(binding.slot),
                    );
                }
            }
            for (binding, buffer) in snapshot
                .fragment_buffers
                .iter()
                .zip(&resolved.fragment_buffers)
            {
                if (1..=4096).contains(&binding.bytes.len()) {
                    encoder.setFragmentBytes_length_atIndex(
                        NonNull::from(&binding.bytes[..]).cast(),
                        binding.bytes.len(),
                        usize::from(binding.slot),
                    );
                } else {
                    encoder.setFragmentBuffer_offset_atIndex(
                        buffer.as_ref().map(SharedMetal::get),
                        0,
                        usize::from(binding.slot),
                    );
                }
            }
            for (binding, texture) in snapshot.textures.iter().zip(&resolved.textures) {
                match binding.stage {
                    SnapshotStage::Vertex => encoder
                        .setVertexTexture_atIndex(Some(texture.get()), usize::from(binding.slot)),
                    SnapshotStage::Fragment => encoder
                        .setFragmentTexture_atIndex(Some(texture.get()), usize::from(binding.slot)),
                }
            }
            for (binding, sampler) in snapshot.samplers.iter().zip(&resolved.samplers) {
                match binding.stage {
                    SnapshotStage::Vertex => encoder.setVertexSamplerState_atIndex(
                        Some(sampler.get()),
                        usize::from(binding.slot),
                    ),
                    SnapshotStage::Fragment => encoder.setFragmentSamplerState_atIndex(
                        Some(sampler.get()),
                        usize::from(binding.slot),
                    ),
                }
            }
            match snapshot.draw {
                DrawKindSnapshot::Primitives {
                    vertex_start,
                    vertex_count,
                    instance_count,
                    base_instance,
                } => {
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                        MTLPrimitiveType::Triangle,
                        vertex_start as usize,
                        vertex_count as usize,
                        instance_count as usize,
                        base_instance as usize,
                    );
                }
                DrawKindSnapshot::Indexed {
                    index_count,
                    index_buffer_offset,
                    instance_count,
                    base_vertex,
                    base_instance,
                    ..
                } => {
                    let index_buffer = resolved
                        .index_buffer
                        .as_ref()
                        .expect("indexed snapshot resolved an index buffer");
                    encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        MTLPrimitiveType::Triangle,
                        index_count as usize,
                        MTLIndexType::UInt32,
                        index_buffer.get(),
                        index_buffer_offset as usize,
                        instance_count as usize,
                        base_vertex as isize,
                        base_instance as usize,
                    );
                }
            }
        }
    }

    /// The single render-pass descriptor shared by every draw in one grouped
    /// batch: attachment identity, extent, depth token and load/store shape
    /// are equal across the group by [`BatchPassKey`], so the first draw's
    /// attachments describe the whole group.
    fn batch_pass_descriptor(
        first: &PreparedBatchDraw<'_>,
    ) -> Result<Retained<MTLRenderPassDescriptor>, MetalError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        for (index, attachment) in first.attachments.iter().enumerate() {
            // SAFETY: index is below the prepared color-format count
            // (validated 1..=8); the descriptor always has eight color
            // attachments. Grouping proved every attachment in the group
            // is this same retained texture with Load/Store.
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(index) };
            color.setTexture(attachment.retained.map(|texture| &**texture));
            color.setLoadAction(MTLLoadAction::Load);
            color.setStoreAction(MTLStoreAction::Store);
        }
        if let Some((token, _)) = first.depth {
            let tex = token.phoenix_v368_depth_texture()?;
            let z = pass.depthAttachment();
            z.setTexture(Some(tex));
            z.setLoadAction(MTLLoadAction::Load);
            z.setStoreAction(MTLStoreAction::Store);
            let stencil = pass.stencilAttachment();
            stencil.setTexture(Some(tex));
            stencil.setLoadAction(MTLLoadAction::Load);
            stencil.setStoreAction(MTLStoreAction::Store);
        }
        Ok(pass)
    }

    /// Encode one same-pass group through a single pass descriptor, one
    /// command buffer, and one completion wait, across the planner's
    /// child-encoder segments of one parallel encoder.
    fn encode_batch_group(
        &self,
        group: &[PreparedBatchDraw<'_>],
        snapshots: &[crate::parallel_encode::DrawSnapshot],
        segments: &[crate::parallel_encode::Segment],
    ) -> Result<Vec<Vec<Vec<u8>>>, MetalError> {
        // Resolve everything fallible before any encoder exists, so a
        // failure leaves no half-encoded command buffer (same discipline
        // as the serial path's hoisted validation).
        let resolved = group
            .iter()
            .zip(snapshots)
            .map(|(draw, snapshot)| self.resolve_batch_draw(draw, snapshot))
            .collect::<Result<Vec<_>, _>>()?;
        autoreleasepool(|_| {
            let first = &group[0];
            let pass = Self::batch_pass_descriptor(first)?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "command buffer creation failed")
            })?;
            let shared_group = SharedRef(group);
            let shared_snapshots = SharedRef(snapshots);
            let shared_resolved = SharedRef(resolved.as_slice());
            crate::parallel_encode::encode_parallel_segments(
                &command,
                &pass,
                segments,
                |segment, encoder| {
                    let group = shared_group.get();
                    let snapshots = shared_snapshots.get();
                    let resolved = shared_resolved.get();
                    for position in segment.start..segment.end {
                        Self::encode_batch_draw_on_encoder(
                            encoder,
                            &group[position],
                            &snapshots[position],
                            &resolved[position],
                        );
                    }
                },
            )?;
            self.batch_groups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            command.commit();
            self.batch_command_buffers
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // One wait for the whole batch (the serial sync path waits
            // per draw). Retained targets return empty outputs, exactly
            // like the single-draw path.
            let draw = PendingDraw {
                command,
                fault: None,
                started: None,
                extent: first.extent,
                target: first
                    .attachments
                    .first()
                    .and_then(|attachment| attachment.retained)
                    .map(Retained::clone),
            };
            let finished = draw.finish();
            self.batch_waits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            finished?;
            Ok(group
                .iter()
                .map(|draw| vec![Vec::new(); draw.attachments.len()])
                .collect())
        })
    }

    /// Encode one same-pass group on one serial render encoder: one command
    /// buffer, one commit and one completion wait for the whole group.
    ///
    /// Draws are encoded in batch order on a single encoder, so
    /// order-dependent state (blending, feedback into the target) keeps
    /// exactly the semantics of the per-draw path, which issued the same
    /// draws in the same order on the same queue. Only the command-buffer
    /// and wait count changes.
    fn encode_batch_group_serially(
        &self,
        group: &[PreparedBatchDraw<'_>],
        snapshots: &[crate::parallel_encode::DrawSnapshot],
    ) -> Result<Vec<Vec<Vec<u8>>>, MetalError> {
        let resolved = group
            .iter()
            .zip(snapshots)
            .map(|(draw, snapshot)| self.resolve_batch_draw(draw, snapshot))
            .collect::<Result<Vec<_>, _>>()?;
        autoreleasepool(|_| {
            let first = &group[0];
            let pass = Self::batch_pass_descriptor(first)?;
            let command = self.queue.commandBuffer().ok_or_else(|| {
                MetalError::new("commandBuffer", "command buffer creation failed")
            })?;
            let encoder = command
                .renderCommandEncoderWithDescriptor(&pass)
                .ok_or_else(|| {
                    MetalError::new(
                        "renderCommandEncoderWithDescriptor",
                        "encoder creation failed",
                    )
                })?;
            for position in 0..group.len() {
                Self::encode_batch_draw_on_encoder(
                    &encoder,
                    &group[position],
                    &snapshots[position],
                    &resolved[position],
                );
            }
            encoder.endEncoding();
            self.batch_groups
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            command.commit();
            self.batch_command_buffers
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let draw = PendingDraw {
                command,
                fault: None,
                started: None,
                extent: first.extent,
                target: first
                    .attachments
                    .first()
                    .and_then(|attachment| attachment.retained)
                    .map(Retained::clone),
            };
            let finished = draw.finish();
            self.batch_waits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            finished?;
            Ok(group
                .iter()
                .map(|draw| vec![Vec::new(); draw.attachments.len()])
                .collect())
        })
    }

    /// Run one batch draw through the pre-existing single-draw
    /// implementation (raw-format semantics, synchronous).
    fn render_one_batch_draw_serially(
        &self,
        draw: &PreparedBatchDraw<'_>,
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        self.render_prepared_color_impl(
            draw.prepared,
            draw.vertex_buffers,
            draw.constants,
            draw.indices,
            draw.vertex_count,
            draw.instance_count,
            draw.extent,
            draw.attachments,
            draw.textures,
            draw.samplers,
            None,
            true,
            draw.depth,
            draw.stencil,
            draw.blend_color,
            None,
        )
    }

    /// Cumulative `(groups, command buffers, waits)` for prepared batch
    /// encoding on this device context. One same-pass group commits exactly
    /// one command buffer and performs exactly one completion wait, so a
    /// successful run has all three counts equal; read deltas around one
    /// [`Self::render_prepared_batch`] call to prove it.
    #[must_use]
    pub fn prepared_batch_encode_stats(&self) -> (usize, usize, usize) {
        (
            self.batch_groups.load(std::sync::atomic::Ordering::Relaxed),
            self.batch_command_buffers
                .load(std::sync::atomic::Ordering::Relaxed),
            self.batch_waits.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Execute a batch of prepared draws into retained targets with
    /// exactly one command buffer (and one host wait) per same-pass group.
    ///
    /// Grouping is by consecutive equal pass identity (attachment
    /// textures, extent, depth token, all-retained Load/Store). Every
    /// groupable group is encoded in order on one serial render encoder by
    /// default, so `N` same-pass draws cost one command buffer, one commit
    /// and one wait instead of `N` of each. With `XENORA_PARALLEL_ENCODE=1`
    /// and at least [`crate::parallel_encode::DEFAULT_PARALLEL_THRESHOLD`]
    /// draws whose snapshots the planner accepts (single pass, strictly
    /// ordered, every draw attested order-insensitive), the group is
    /// encoded across `MTLParallelRenderCommandEncoder` child segments
    /// instead; a group the planner refuses stays on the serial batch.
    /// Ungroupable draws (fresh or seeded attachments, no attachments) run
    /// through the exact single-draw implementation unchanged.
    ///
    /// Returns one output vector per draw: one empty vector per
    /// attachment (bytes stay in the caller's retained textures), as in
    /// the single-draw retained path.
    pub fn render_prepared_batch(
        &self,
        draws: &[PreparedBatchDraw<'_>],
    ) -> Result<Vec<Vec<Vec<u8>>>, MetalError> {
        let config = crate::parallel_encode::ParallelEncodeConfig::from_env();
        let keys: Vec<BatchPassKey> = draws.iter().map(batch_pass_key).collect();
        let mut outputs = Vec::with_capacity(draws.len());
        for (start, end) in consecutive_group_ranges(&keys) {
            let group = &draws[start..end];
            if !keys[start].groupable {
                for draw in group {
                    outputs.push(self.render_one_batch_draw_serially(draw)?);
                }
                continue;
            }
            for draw in group {
                self.validate_batch_draw(draw)?;
                // Same bookkeeping the serial path records once a draw
                // is known to encode.
                self.record_drawn_pipeline(draw.prepared.key_hash());
            }
            let pass_key = batch_pass_key_hash(&keys[start]);
            let snapshots: Vec<crate::parallel_encode::DrawSnapshot> = group
                .iter()
                .enumerate()
                .map(|(index, draw)| capture_batch_snapshot((start + index) as u64, pass_key, draw))
                .collect();
            let parallel_segments = if config.enabled && group.len() >= config.threshold {
                match crate::parallel_encode::plan_parallel_encode(&snapshots, &config) {
                    crate::parallel_encode::EncodePlan::Parallel { segments } => Some(segments),
                    crate::parallel_encode::EncodePlan::Serial { .. } => None,
                }
            } else {
                None
            };
            match batch_group_mode(keys[start].groupable, parallel_segments.is_some()) {
                BatchGroupMode::Parallel => {
                    let segments = parallel_segments.expect("parallel mode has segments");
                    outputs.extend(self.encode_batch_group(group, &snapshots, &segments)?);
                }
                BatchGroupMode::SerialBatch => {
                    outputs.extend(self.encode_batch_group_serially(group, &snapshots)?);
                }
                BatchGroupMode::PerDraw => {
                    unreachable!("ungroupable draws were handled above")
                }
            }
        }
        Ok(outputs)
    }
}

#[cfg(test)]
mod batch_grouping_tests {
    use super::*;

    fn key(color: u64, extent: [usize; 2], depth: u64, groupable: bool) -> BatchPassKey {
        BatchPassKey {
            color_identities: vec![color],
            extent,
            depth_identity: depth,
            load_store_tag: u8::from(groupable),
            groupable,
        }
    }

    #[test]
    fn consecutive_groups_merge_equal_groupable_keys_only() {
        let a = key(1, [640, 480], 9, true);
        let b = key(2, [640, 480], 9, true);
        let fresh = key(0, [640, 480], 0, false);
        let keys = vec![
            a.clone(),
            a.clone(),
            a.clone(),
            b.clone(),
            b,
            fresh.clone(),
            fresh.clone(),
            a,
        ];
        assert_eq!(
            consecutive_group_ranges(&keys),
            vec![(0, 3), (3, 5), (5, 6), (6, 7), (7, 8)]
        );
        assert_eq!(consecutive_group_ranges(&[]), Vec::<(usize, usize)>::new());
    }

    #[test]
    fn extent_or_depth_change_starts_a_new_group() {
        let base = key(1, [640, 480], 9, true);
        let other_extent = key(1, [320, 480], 9, true);
        let other_depth = key(1, [640, 480], 10, true);
        let keys = vec![base.clone(), other_extent, base.clone(), other_depth, base];
        assert_eq!(
            consecutive_group_ranges(&keys),
            vec![(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)]
        );
    }

    #[test]
    fn pass_key_hash_distinguishes_identity_extent_and_depth() {
        let base = key(1, [640, 480], 9, true);
        let hash = batch_pass_key_hash(&base);
        assert_eq!(hash, batch_pass_key_hash(&base.clone()));
        assert_ne!(hash, batch_pass_key_hash(&key(2, [640, 480], 9, true)));
        assert_ne!(hash, batch_pass_key_hash(&key(1, [320, 480], 9, true)));
        assert_ne!(hash, batch_pass_key_hash(&key(1, [640, 480], 10, true)));
        assert_ne!(hash, batch_pass_key_hash(&key(1, [640, 480], 9, false)));
    }

    #[test]
    fn groupable_runs_serial_batch_by_default_and_parallel_only_when_accepted() {
        // Default: no parallel plan, so the whole group takes one serial
        // batch (one command buffer, one commit, one wait).
        assert_eq!(batch_group_mode(true, false), BatchGroupMode::SerialBatch);
        // Planner accepted under the env gate: the parallel encoder.
        assert_eq!(batch_group_mode(true, true), BatchGroupMode::Parallel);
        // Ungroupable attachments always keep the per-draw path.
        assert_eq!(batch_group_mode(false, false), BatchGroupMode::PerDraw);
        assert_eq!(batch_group_mode(false, true), BatchGroupMode::PerDraw);
        // A run of equal groupable keys is exactly one group, so the mode
        // is applied once for the whole run.
        let a = key(1, [64, 64], 0, true);
        assert_eq!(
            consecutive_group_ranges(&[a.clone(), a.clone(), a]),
            vec![(0, 3)]
        );
    }
}

#[cfg(test)]
mod parallel_readback {
    use super::*;
    #[test]
    #[ignore = "requires native Metal child encoders"]
    fn parallel_stripes_match_serial() {
        use crate::parallel_encode::{EncodePlan, ParallelEncodeConfig, plan_parallel_encode};
        let gpu = NativeCompute::new().unwrap();
        let source = r#"
#include <metal_stdlib>
using namespace metal;
struct Out { float4 p [[position]]; float4 c; };
vertex Out stripe(const device float4 *data [[buffer(0)]], uint i [[vertex_id]],
                  constant float4 &mask [[buffer(1)]]) {
    return Out{data[i], data[6] * mask.x};
}
fragment float4 paint(Out in [[stage_in]], constant float4 &mask [[buffer(1)]]) {
    return in.c * mask.y;
}
"#;
        let desc = PreparedPipelineDesc::single_rgba8(source.to_owned(), "stripe", "paint");
        let prepared = gpu.prepare_render_pipeline(&desc).unwrap();
        let streams: Vec<Vec<u8>> = (0..64)
            .map(|i| {
                let x = i as f32 / 32. - 1.;
                let y = x + 1. / 32.;
                [
                    x,
                    -1.,
                    0.,
                    1.,
                    y,
                    -1.,
                    0.,
                    1.,
                    x,
                    1.,
                    0.,
                    1.,
                    x,
                    1.,
                    0.,
                    1.,
                    y,
                    -1.,
                    0.,
                    1.,
                    y,
                    1.,
                    0.,
                    1.,
                    i as f32 / 255.,
                    1.,
                    0.,
                    1.,
                ]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect()
            })
            .collect();
        let bindings: Vec<_> = streams
            .iter()
            .map(|bytes| [MetalBufferStream { slot: 0, bytes }])
            .collect();
        // Alternate inline and buffer-backed constants, consumed by both stages.
        let mask = 1.0f32.to_le_bytes().repeat(1028);
        let constants = [16, mask.len()].map(|len| {
            [MetalBufferStream {
                slot: 1,
                bytes: &mask[..len],
            }]
        });
        let render = |parallel: bool| {
            // SAFETY: fixed nonzero dimensions and a four-byte renderable format.
            let td = unsafe {
                objc2_metal::MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::RGBA8Unorm,64,4,false)
            };
            td.setStorageMode(objc2_metal::MTLStorageMode::Shared);
            td.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
            let target = gpu.device().newTextureWithDescriptor(&td).unwrap();
            let attachments = [PreparedColorAttachment {
                clear: [0; 4],
                initial: None,
                retained: Some(&target),
            }];
            let draws: Vec<_> = bindings
                .iter()
                .enumerate()
                .map(|(index, buffers)| PreparedBatchDraw {
                    prepared: &prepared,
                    vertex_buffers: buffers,
                    constants: &constants[index % 2],
                    indices: None,
                    vertex_count: 6,
                    instance_count: 1,
                    extent: [64, 4],
                    attachments: &attachments,
                    textures: &[],
                    samplers: &[],
                    depth: None,
                    stencil: None,
                    blend_color: [0.; 4],
                    order_sensitive: false,
                })
                .collect();
            if parallel {
                let key = batch_pass_key_hash(&batch_pass_key(&draws[0]));
                let snapshots: Vec<_> = draws
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        gpu.validate_batch_draw(d).unwrap();
                        capture_batch_snapshot(i as u64, key, d)
                    })
                    .collect();
                let EncodePlan::Parallel { segments } =
                    plan_parallel_encode(&snapshots, &ParallelEncodeConfig::enabled_with(64, 4))
                else {
                    panic!("expected parallel plan")
                };
                assert!(segments.len() > 1);
                gpu.encode_batch_group(&draws, &snapshots, &segments)
                    .unwrap();
            } else {
                for draw in &draws {
                    gpu.render_one_batch_draw_serially(draw).unwrap();
                }
            }
            // SAFETY: both paths waited for their retained target writes.
            unsafe { crate::presentation::MetalPresenter::read_texture_rgba8(&target, 64, 4) }
                .unwrap()
        };
        let expected: Vec<_> = (0..64u8).flat_map(|i| [i, 255, 0, 255]).collect();
        assert_eq!(render(false), expected.repeat(4));
        assert_eq!(render(true), expected.repeat(4));
    }
}
