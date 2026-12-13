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
            Some(pool.swap_remove(index).texture)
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
            let pooled_bytes = pool.iter().map(|entry| entry.bytes).sum::<usize>();
            if pool.len() < MAX_POOLED_RENDER_TARGETS
                && bytes <= MAX_POOLED_RENDER_TARGET_BYTES.saturating_sub(pooled_bytes)
            {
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
            if synchronous {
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
