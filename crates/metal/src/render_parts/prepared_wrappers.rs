impl NativeCompute {
    /// Draw geometry into an RGBA8Unorm target using an already-prepared native pipeline.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline(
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
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
    ) -> Result<Vec<u8>, MetalError> {
        self.render_prepared_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            index_buffer,
            vertex_count,
            instance_count,
            [width, height],
            clear,
            initial_pixels,
            sampled,
            None,
            false,
            None,
            None,
            [0.0; 4],
            None,
        )
    }

    /// Draw into a retained target texture in place (load action, no
    /// initial upload, no readback); the result stays in `target`. The
    /// draw completes synchronously before this returns, so the caller
    /// may read the texture immediately afterwards. This is the general
    /// bindings counterpart of `render_prepared_pipeline_into_texture_checked`;
    /// its pixels are never copied to or from CPU memory.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline_into_texture(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        [width, height]: [usize; 2],
        sampled: Option<(
            &crate::texture_pipeline::MetalRgba8Texture,
            &crate::sampler::MetalSampler,
        )>,
        target: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<(), MetalError> {
        self.render_prepared_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            index_buffer,
            vertex_count,
            instance_count,
            [width, height],
            [0, 0, 0, 255],
            None,
            sampled,
            None,
            false,
            None,
            None,
            [0.0; 4],
            Some(target),
        )?;
        Ok(())
    }

    /// Checked draw path for translated V36 shaders; the fault word is
    /// owned by the renderer, not supplied by guest memory.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        fault_slot: u8,
        blend_color: [f32; 4],
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36 root ABI", "short or unaligned packet"));
        }
        let declared =
            u32::from_le_bytes(root.bytes[..4].try_into().expect("checked header")) as usize;
        let expected = declared.checked_add(19).map(|n| n & !3);
        if declared == 0 || expected != Some(root.bytes.len()) {
            return Err(MetalError::new(
                "V36 root ABI",
                "declared extent disagrees with actual Metal buffer",
            ));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            index_buffer,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial_pixels,
            None,
            Some(fault_slot),
            false,
            None,
            None,
            blend_color,
            None,
        )
    }

    /// Return native format bytes (not normalized RGBA8). Checked V36 root
    /// and fault ABI is identical to the existing RGBA8 wrapper.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_pipeline_raw_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial_pixels: Option<&[u8]>,
        fault_slot: u8,
        blend_color: [f32; 4],
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36.6 root ABI", "invalid packet"));
        }
        let declared = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if declared == 0 || declared.checked_add(19).map(|n| n & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V36.6 root ABI", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            index_buffer,
            vertex_count,
            instance_count,
            extent,
            clear,
            initial_pixels,
            None,
            Some(fault_slot),
            true,
            None,
            None,
            blend_color,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v368_render_depth_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        fault_slot: u8,
        depth: &crate::resources::PhoenixV16Msaa,
        state: DepthState,
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36.8 root", "bad packet"));
        }
        let n = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if n == 0 || n.checked_add(19).map(|v| v & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V36.8 root", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            indices,
            count,
            1,
            extent,
            clear,
            initial,
            None,
            Some(fault_slot),
            true,
            Some((depth, state)),
            None,
            [0.0; 4],
            None,
        )
    }

    /// Same checked shader ABI, with explicit D3D12 symmetric stencil state.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v371_render_stencil_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        indices: Option<(&[u32], u32)>,
        count: u32,
        extent: [usize; 2],
        clear: [u8; 4],
        initial: Option<&[u8]>,
        fault_slot: u8,
        depth: &crate::resources::PhoenixV16Msaa,
        state: DepthState,
        stencil: [u32; 7],
        reference: u32,
        blend_color: [f32; 4],
    ) -> Result<Vec<u8>, MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V37.1 root", "bad packet"));
        }
        let n = u32::from_le_bytes(root.bytes[..4].try_into().unwrap()) as usize;
        if n == 0 || n.checked_add(19).map(|v| v & !3) != Some(root.bytes.len()) {
            return Err(MetalError::new("V37.1 root", "extent mismatch"));
        }
        self.render_prepared_impl(
            prepared,
            &[root],
            &[],
            indices,
            count,
            1,
            extent,
            clear,
            initial,
            None,
            Some(fault_slot),
            true,
            Some((depth, state)),
            Some((stencil, reference)),
            blend_color,
            None,
        )
    }
    fn phoenix_v371_depth_state(
        &self,
        state: DepthState,
        stencil: [u32; 7],
    ) -> Result<Retained<ProtocolObject<dyn MTLDepthStencilState>>, MetalError> {
        use objc2_metal::{MTLStencilDescriptor, MTLStencilOperation as O};
        if stencil[0] == 0 {
            return self.depth_state(state);
        }
        let err = || MetalError::new("V37.1 stencil", "invalid stencil state");
        if stencil[0] != 1 || stencil[1] > 255 || stencil[2] > 255 {
            return Err(err());
        }
        let op = |n| {
            Ok(match n {
                1 => O::Keep,
                2 => O::Zero,
                3 => O::Replace,
                4 => O::IncrementClamp,
                5 => O::DecrementClamp,
                6 => O::Invert,
                7 => O::IncrementWrap,
                8 => O::DecrementWrap,
                _ => return Err(err()),
            })
        };
        let compare = match stencil[6] {
            1 => DepthCompare::Never,
            2 => DepthCompare::Less,
            3 => DepthCompare::Equal,
            4 => DepthCompare::LessEqual,
            5 => DepthCompare::Greater,
            6 => DepthCompare::NotEqual,
            7 => DepthCompare::GreaterEqual,
            8 => DepthCompare::Always,
            _ => return Err(err()),
        };
        let face = MTLStencilDescriptor::new();
        face.setStencilCompareFunction(compare.metal());
        face.setStencilFailureOperation(op(stencil[3])?);
        face.setDepthFailureOperation(op(stencil[4])?);
        face.setDepthStencilPassOperation(op(stencil[5])?);
        face.setReadMask(stencil[1]);
        face.setWriteMask(stencil[2]);
        let d = MTLDepthStencilDescriptor::new();
        d.setDepthCompareFunction(state.compare.metal());
        d.setDepthWriteEnabled(state.write);
        d.setFrontFaceStencil(Some(&face));
        d.setBackFaceStencil(Some(&face));
        self.device
            .newDepthStencilStateWithDescriptor(&d)
            .ok_or_else(|| MetalError::new("V37.1 stencil", "native state creation failed"))
    }

    /// Draw independently authored, bounds-checked translated MSL with
    /// multiple sampled resources. The caller must prove buffer extents and
    /// texture initialization before calling. Returns native format bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_resource_bindings(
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
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
    ) -> Result<Vec<u8>, MetalError> {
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
            textures,
            samplers,
            fault_slot,
            true,
            depth,
            stencil,
            [0.0; 4],
            None,
            None,
        )
    }

    /// Draw into N color attachments with one prepared native pipeline.
    ///
    /// `attachments` must have exactly one entry per prepared color format, in
    /// the same order, so pixel-shader output `[[color(i)]]` lands in
    /// attachment `i`. Native-format bytes are returned per attachment; a
    /// retained attachment returns an empty vector because its contents stay
    /// in the caller's texture. The caller must prove buffer extents and
    /// texture initialization before calling.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_prepared_color_targets(
        &self,
        prepared: &PreparedRenderPipeline,
        vertex_buffers: &[MetalBufferStream<'_>],
        constant_buffers: &[MetalBufferStream<'_>],
        indices: Option<(&[u32], u32)>,
        vertex_count: u32,
        instance_count: u32,
        extent: [usize; 2],
        attachments: &[PreparedColorAttachment<'_>],
        textures: &[MetalTextureBinding<'_>],
        samplers: &[MetalSamplerBinding<'_>],
        fault_slot: Option<u8>,
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
    ) -> Result<Vec<Vec<u8>>, MetalError> {
        self.render_prepared_color_impl(
            prepared,
            vertex_buffers,
            constant_buffers,
            indices,
            vertex_count,
            instance_count,
            extent,
            attachments,
            textures,
            samplers,
            fault_slot,
            true,
            depth,
            stencil,
            [0.0; 4],
            None,
        )
    }

    /// Checked draw rendered directly into a retained target texture
    /// (load action, no initial upload, no readback). The caller owns
    /// ordering: the token texture must not be read until this returns
    /// (the call waits for completion internally).
    #[allow(clippy::too_many_arguments)]
    pub fn render_prepared_pipeline_into_texture_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend_color: [f32; 4],
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        target: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<(), MetalError> {
        self.render_retained_with_stencil_checked(
            prepared, root, index_buffer, vertex_count, extent, fault_slot,
            blend_color, depth, None, target,
        )
    }

    /// Retained draw with the same stencil contract as the readback path.
    #[allow(clippy::too_many_arguments)]
    pub fn render_retained_with_stencil_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend_color: [f32; 4],
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
        target: &Retained<ProtocolObject<dyn MTLTexture>>,
    ) -> Result<(), MetalError> {
        self.encode_retained_checked(
            prepared, root, index_buffer, vertex_count, extent, fault_slot,
            blend_color, depth, stencil, target, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_retained_checked(
        &self,
        prepared: &PreparedRenderPipeline,
        root: MetalBufferStream<'_>,
        index_buffer: Option<(&[u32], u32)>,
        vertex_count: u32,
        extent: [usize; 2],
        fault_slot: u8,
        blend_color: [f32; 4],
        depth: Option<(&crate::resources::PhoenixV16Msaa, DepthState)>,
        stencil: Option<([u32; 7], u32)>,
        target: &Retained<ProtocolObject<dyn MTLTexture>>,
        pending: Option<&mut std::collections::VecDeque<PendingDraw>>,
    ) -> Result<(), MetalError> {
        if root.bytes.len() < 16 || root.bytes.len() % 4 != 0 {
            return Err(MetalError::new("V36 into-texture root ABI", "short or unaligned packet"));
        }
        let declared =
            u32::from_le_bytes(root.bytes[..4].try_into().expect("checked header")) as usize;
        let expected = declared.checked_add(19).map(|n| n & !3);
        if declared == 0 || expected != Some(root.bytes.len()) {
            return Err(MetalError::new(
                "V36 into-texture root ABI",
                "declared extent disagrees with actual Metal buffer",
            ));
        }
        self.render_prepared_bindings_impl(
            prepared,
            &[root],
            &[],
            index_buffer,
            vertex_count,
            1,
            extent,
            [0, 0, 0, 255],
            None,
            &[],
            &[],
            Some(fault_slot),
            false,
            depth,
            stencil,
            blend_color,
            Some(target),
            pending,
        )?;
        Ok(())
    }
}
