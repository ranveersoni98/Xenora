impl NativeCompute {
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
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_prepared_bindings_impl(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        [width, height]: [usize; 2],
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
    ) -> Result<Vec<u8>, MetalError> {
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
        if prepared.color_formats.len() != 1
            || ((depth.is_some()
                && prepared.depth_format != PreparedDepthFormat::Depth32FloatStencil8)
                || (depth.is_none() && prepared.depth_format != PreparedDepthFormat::None))
            || prepared.sample_count != 1
            || (!raw_format && prepared.color_formats[0] != PreparedRenderTargetFormat::Rgba8Unorm)
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "unsupported attachment configuration",
            ));
        }
        let format = prepared.color_formats[0];
        let bpp = format.phoenix_v366_bpp();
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
        if let Some(existing) = initial_pixels
            && existing.len() != pixels * bpp
        {
            return Err(MetalError::new(
                "render_with_prepared_pipeline",
                "initial_pixels length does not match viewport",
            ));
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
        // Validation passed: this draw will encode with `prepared`, so
        // record its key hash in the drawn manifest when one is enabled.
        // No-op when no manifest is enabled.
        self.record_drawn_pipeline(prepared.key_hash());

        autoreleasepool(|_| {
            // SAFETY: The nonzero dimensions are bounded by MAX_PIXELS, and RGBA8Unorm is renderable.
            let texture_descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format.metal(),
                    width,
                    height,
                    false,
                )
            };
            texture_descriptor.setStorageMode(MTLStorageMode::Shared);
            texture_descriptor.setUsage(MTLTextureUsage::RenderTarget);
            let texture = if let Some(target) = target_texture {
                if target.pixelFormat() != format.metal()
                    || target.width() != width
                    || target.height() != height
                {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "target format/extent mismatch",
                    ));
                }
                target.clone()
            } else {
                self.device
                    .newTextureWithDescriptor(&texture_descriptor)
                    .ok_or_else(|| {
                        MetalError::new(
                            "newTextureWithDescriptor",
                            "render target allocation failed",
                        )
                    })?
            };

            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            let [red, green, blue, alpha] = clear.map(|value| f64::from(value) / 255.0);
            // SAFETY: Slot 0 is always present on MTLRenderPassDescriptor.
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&texture));
            if target_texture.is_some() {
                if initial_pixels.is_some() {
                    return Err(MetalError::new(
                        "render_into_texture",
                        "initial_pixels upload not allowed with in-place target",
                    ));
                }
                color.setLoadAction(MTLLoadAction::Load);
            } else if let Some(existing) = initial_pixels {
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                };
                // SAFETY: existing has length width * height * 4 and texture is RGBA8Unorm Shared.
                unsafe {
                    texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        NonNull::new(existing.as_ptr().cast_mut().cast()).expect("non-null pixels"),
                        width * bpp,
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
                if index_count == 0
                    || !index_count.is_multiple_of(3)
                    || indices.len() < index_count as usize
                {
                    return Err(MetalError::new(
                        "render_with_prepared_pipeline",
                        "invalid index buffer count",
                    ));
                }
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
            complete_command(&command)?;
            if let Some(buffer) = fault_buffer {
                // SAFETY: the renderer allocated one shared u32, initialized it,
                // and waited for the command buffer to complete before reading.
                let status = unsafe { buffer.contents().cast::<u32>().as_ptr().read() };
                if status != 0 {
                    return Err(MetalError::new(
                        "V36 shader execution",
                        format!("translated graphics fault bits {status:#x}"),
                    ));
                }
            }
            drop(retained_buffers);

            if target_texture.is_some() {
                return Ok(Vec::new());
            }
            let mut out = vec![0u8; pixels * bpp];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            // SAFETY: out has length width * height * 4 and texture is RGBA8Unorm Shared.
            unsafe {
                texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::new(out.as_mut_ptr().cast()).expect("non-null pixel buffer"),
                    width * bpp,
                    region,
                    0,
                );
            }
            Ok(out)
        })
    }
}
