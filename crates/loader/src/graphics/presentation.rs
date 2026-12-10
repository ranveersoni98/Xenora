impl GraphicsContext {
    /// Install an optional native presenter invoked during explicit swapchain Present.
    pub fn set_native_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.native_presenter = Some(Box::new(presenter));
    }

    /// Total committed bytes across all live resources in this context.
    pub fn total_allocated_resource_bytes(&self) -> usize {
        self.resources.values().map(|r| r.data.len()).sum()
    }

    /// Snapshot of all explicitly presented swapchain frames in presentation order.
    pub fn presented_frames_snapshot(&self) -> Vec<SwapChainPresentedFrame> {
        self.presented_frames.lock().unwrap().clone()
    }

    fn supported_swapchain_format(format: u32) -> bool {
        matches!(format, 28 | 29 | 87 | 91)
    }

    /// Create swapchain back-buffer Texture2D resources on `desc.device` in PRESENT state.
    pub fn create_swapchain_resources(
        &mut self,
        desc: SwapChainDesc,
    ) -> Result<(u32, Vec<GraphicsHandle>), GraphicsError> {
        let queue = self
            .queues
            .get(&desc.queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if queue.device != desc.device || !self.devices.contains_key(&desc.device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if queue.list_type != CommandListType::Direct {
            return Err(GraphicsError::Unsupported(
                "swapchain requires direct command queue",
            ));
        }
        if !(1..=4096).contains(&desc.width)
            || !(1..=4096).contains(&desc.height)
            || !(2..=8).contains(&desc.buffer_count)
            || !Self::supported_swapchain_format(desc.format)
            || !matches!(desc.swap_effect, 3 | 4)
        {
            return Err(GraphicsError::Unsupported("unsupported swapchain desc"));
        }
        let mut buffers = Vec::with_capacity(desc.buffer_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(desc.width),
            height: desc.height,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..desc.buffer_count {
            match self.create_committed_resource(
                desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = desc.format;
                    }
                    buffers.push(h);
                }
                Err(err) => {
                    for allocated in buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let id = self.next_swapchain_id;
        self.next_swapchain_id = self.next_swapchain_id.wrapping_add(1).max(1);
        self.swapchains.insert(
            id,
            SwapChainInstance {
                desc,
                buffers: buffers.clone(),
                current_index: 0,
                present_count: 0,
            },
        );
        Ok((id, buffers))
    }

    pub fn swapchain_buffers(&self, swapchain_id: u32) -> Result<&[GraphicsHandle], GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.buffers.as_slice())
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_current_index(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.current_index as u32)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_desc(&self, swapchain_id: u32) -> Result<SwapChainDesc, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.desc)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    pub fn swapchain_present_count(&self, swapchain_id: u32) -> Result<u32, GraphicsError> {
        self.swapchains
            .get(&swapchain_id)
            .map(|sc| sc.present_count)
            .ok_or(GraphicsError::InvalidResourceHandle)
    }

    /// Replace swapchain back buffers once no back buffer has live GPU/recorded/external refs.
    pub fn resize_swapchain_resources(
        &mut self,
        swapchain_id: u32,
        buffer_count: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> Result<(Vec<GraphicsHandle>, Vec<GraphicsHandle>), GraphicsError> {
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .clone();
        let new_count = if buffer_count == 0 {
            sc.desc.buffer_count
        } else {
            buffer_count
        };
        let new_w = if width == 0 { sc.desc.width } else { width };
        let new_h = if height == 0 { sc.desc.height } else { height };
        let new_fmt = if format == 0 { sc.desc.format } else { format };
        if !(2..=8).contains(&new_count)
            || !(1..=4096).contains(&new_w)
            || !(1..=4096).contains(&new_h)
            || !Self::supported_swapchain_format(new_fmt)
        {
            return Err(GraphicsError::Unsupported(
                "invalid swapchain resize params",
            ));
        }
        for &buf in &sc.buffers {
            if self.resource_reference_count(buf) != 0 {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
        }
        let mut new_buffers = Vec::with_capacity(new_count as usize);
        let rdesc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: u64::from(new_w),
            height: new_h,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        for _ in 0..new_count {
            match self.create_committed_resource(
                sc.desc.device,
                rdesc.clone(),
                ResourceStates::PRESENT,
                None,
            ) {
                Ok(h) => {
                    if let Some(res) = self.resources.get_mut(&h) {
                        res.dxgi_format = new_fmt;
                    }
                    new_buffers.push(h);
                }
                Err(err) => {
                    for allocated in new_buffers {
                        let _ = self.destroy_resource(allocated);
                    }
                    return Err(err);
                }
            }
        }
        let old_buffers = sc.buffers.clone();
        for &old in &old_buffers {
            self.destroy_resource(old)?;
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.desc.buffer_count = new_count;
        entry.desc.width = new_w;
        entry.desc.height = new_h;
        entry.desc.format = new_fmt;
        entry.desc.flags = flags;
        entry.buffers = new_buffers.clone();
        entry.current_index = 0;
        Ok((old_buffers, new_buffers))
    }

    /// Explicitly present the current back buffer after verifying GPU completion,
    /// PRESENT resource state, genuine draw production, and pixel integrity.
    // Explicit console presentation of a completed, live display resource.
    // A real clear is allowed but is not counted as a draw. No implicit
    // swapchain, forced wait, or synthesized frame is introduced.
    // Sticky evidence of a completed native draw explicitly presented via
    // console PresentX; a clear-only frame never sets this bit.
    pub fn phoenix_v36_5_native_draw_presented(&self)->bool {self.phoenix_v36_5_presented_draw}

    pub(crate) fn phoenix_v36_4_present_display(&mut self,queue:GraphicsHandle,target:GraphicsHandle)->Result<(),GraphicsError>{
        let q=self.queues.get(&queue).ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.list_type!=CommandListType::Direct || q.phoenix_v36_failed || q.phoenix_v33_failed
            || self.phoenix_v36_pending(queue) || self.phoenix_v33_pending(queue) || self.frame.pending_on(queue)
            || self.queues.values().any(|q|q.in_flight.iter().any(|s|s.resources.contains(&target))) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let r=self.resources.get(&target).ok_or(GraphicsError::InvalidResourceHandle)?;
        eprintln!("[PHOENIX-V36.5-PRESENT-STATE] target={target:?} state={:#x} backing={:?} clear_epoch={} draw_epoch={} presented_epoch={} draws={} bytes={}",r.state.0,r.guest_backing_addr,r.phoenix_v36_4_clear_epoch,r.rendered_epoch,r.presented_epoch,r.draw_count_since_present,r.data.len());
        let w=usize::try_from(r.desc.width).map_err(|_|GraphicsError::InvalidDescriptor)?;
        let h=r.desc.height as usize;
        if r.device!=q.device || r.guest_backing_addr.is_none() || r.desc.dimension!=ResourceDimension::Texture2D
            || r.texture_format!=Some(TextureFormat::Rgba8Unorm) || r.desc.depth_or_array_size!=1 || r.desc.mip_levels!=1
            || !matches!(r.state.0,0|4|8) || w==0 || h==0 || w>4096 || h>4096
            || w.checked_mul(h).and_then(|n|n.checked_mul(4))!=Some(r.data.len())
            || (r.rendered_epoch==0 && r.phoenix_v36_4_clear_epoch==0) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self.backend_id!=GraphicsBackendId::MetalNative {return Err(GraphicsError::NativeMetalRequired);}
        let seq=self.present_sequence.checked_add(1).ok_or(GraphicsError::SubmissionFailed)?;
        let pixels=r.data.clone();let draws=r.draw_count_since_present;
        let genuine_draw=draws>0 && r.rendered_epoch>r.presented_epoch
            && r.last_submitted_ns<=r.last_gpu_completed_ns
            && r.last_gpu_completed_ns<=monotonic_nanos();
        self.native_presenter.as_ref().ok_or(GraphicsError::NativeMetalRequired)?(&pixels,w,h,seq)?;
        self.phoenix_v36_5_presented_draw|=genuine_draw;
        if std::env::var_os("XENORA_PHOENIX_V36_8_FRAME_CONTENT").is_some_and(|v|v=="1"){
            let mut hash=0xcbf29ce484222325u64;let mut varied=false;
            if let Some(first)=pixels.get(..4){for p in pixels.chunks_exact(4){varied|=p!=first;for &b in p{hash=(hash^u64::from(b)).wrapping_mul(0x100000001b3);}}}
            eprintln!("[PHOENIX-V36.8-FRAME-CONTENT] hash={hash:016x} varied_pixels={varied} draws={draws}");
        }
        eprintln!("[PHOENIX-V36.5-FRAME-EVIDENCE] sequence={seq} genuine_draw={genuine_draw} draws={draws}");
        let r=self.resources.get_mut(&target).ok_or(GraphicsError::InvalidResourceHandle)?;
        r.presented_epoch=r.rendered_epoch;r.draw_count_since_present=0;
        self.present_sequence=seq;
        if let Ok(mut pres)=self.last_presentation.lock(){
            pres.width=w;pres.height=h;pres.pixels=pixels;pres.frame_index=seq;pres.draw_count=draws;pres.backend=Some(self.backend_id);
        }
        eprintln!("[PHOENIX-V36.4-PRESENTED] seq={seq} target={target:?} size={w}x{h} draws={draws}; explicit guest plane");
        Ok(())
    }

    pub fn present_swapchain(
        &mut self,
        swapchain_id: u32,
        sync_interval: u32,
        flags: u32,
    ) -> Result<Option<SwapChainPresentedFrame>, GraphicsError> {
        if sync_interval > 4 {
            return Err(GraphicsError::Unsupported("invalid DXGI sync interval"));
        }
        let sc = self
            .swapchains
            .get(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?
            .clone();
        let buffer_index = sc.current_index as u32;
        let buf_handle = *sc
            .buffers
            .get(sc.current_index)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        // Reject while any in-flight queue submission still owns this buffer.
        if self.queues.values().any(|q| {
            q.in_flight
                .iter()
                .any(|s| s.resources.contains(&buf_handle))
        }) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if flags & 0x1 != 0 {
            // DXGI_PRESENT_TEST: verify swapchain + queue state without advancing frames.
            return Ok(None);
        }
        let (width, height, pixels, draw_count, submitted_ns, gpu_completed_ns) = {
            let res = self
                .resources
                .get(&buf_handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.desc.dimension != ResourceDimension::Texture2D
                || res.state != ResourceStates::PRESENT
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            if res.rendered_epoch == 0
                || res.rendered_epoch <= res.presented_epoch
                || res.draw_count_since_present == 0
            {
                return Err(GraphicsError::ResourceLifetimeViolation);
            }
            let w = res.desc.width as usize;
            let h = res.desc.height as usize;
            let expected_len = w
                .checked_mul(h)
                .and_then(|n| n.checked_mul(4))
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.data.len() != expected_len {
                return Err(GraphicsError::InvalidResourceHandle);
            }
            (
                w,
                h,
                res.data.clone(),
                res.draw_count_since_present,
                res.last_submitted_ns,
                res.last_gpu_completed_ns,
            )
        };
        let next_seq = self.present_sequence.saturating_add(1);
        if let Some(native_presenter) = &self.native_presenter {
            native_presenter(&pixels, width, height, next_seq)?;
        }
        let mut hasher = Sha256::new();
        hasher.update(&pixels);
        let digest: [u8; 32] = hasher.finalize().into();
        let presented_ns = monotonic_nanos().max(gpu_completed_ns);
        {
            let res = self.resources.get_mut(&buf_handle).unwrap();
            res.presented_epoch = res.rendered_epoch;
            res.draw_count_since_present = 0;
        }
        self.present_sequence = next_seq;
        let frame_record = SwapChainPresentedFrame {
            swapchain_id,
            buffer_index,
            width,
            height,
            pixels: pixels.clone(),
            pixel_sha256: digest,
            present_sequence: next_seq,
            draw_count,
            submitted_ns,
            gpu_completed_ns,
            presented_ns,
            backend: self.backend_id,
        };
        if let Ok(mut list) = self.presented_frames.lock() {
            if list.len() >= 256 {
                list.remove(0);
            }
            list.push(frame_record.clone());
        }
        if let Ok(mut latest) = self.last_swapchain_presentation.lock() {
            *latest = Some(frame_record.clone());
        }
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = width;
            pres.height = height;
            pres.pixels = pixels;
            pres.frame_index = next_seq;
            pres.draw_count = draw_count;
            pres.backend = Some(self.backend_id);
        }
        let entry = self.swapchains.get_mut(&swapchain_id).unwrap();
        entry.current_index = (entry.current_index + 1) % entry.buffers.len();
        entry.present_count = entry.present_count.saturating_add(1);
        Ok(Some(frame_record))
    }

    pub fn destroy_swapchain(
        &mut self,
        swapchain_id: u32,
    ) -> Result<Vec<GraphicsHandle>, GraphicsError> {
        let sc = self
            .swapchains
            .remove(&swapchain_id)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        Ok(sc.buffers)
    }

}
