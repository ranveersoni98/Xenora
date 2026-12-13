/// Colour space of an HDR10 (PQ over BT.2020) plane:
/// `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`. Matches larp's
/// `HDR10_COLOUR_SPACE` (`larp-gpu/src/queue.rs`).
pub(crate) const HDR10_COLOUR_SPACE: u32 = 12;

/// Upper bound on planes admitted by one console present. The guest hands
/// the display one or two planes (a scene plane plus, where its video
/// settings ask for a user interface of its own size, a second plane its
/// HUD phase draws the whole interface into); eight leaves headroom while
/// keeping guest-memory walks and composition bounded and checked.
pub(crate) const MAX_PRESENT_PLANES: usize = 8;

/// Bytes per guest plane record in a `PresentX` planes array: 72-byte
/// records holding the frame token at +0, the resource count at +8, the
/// resources pointer at +16, the source pointer at +24, the placement
/// pointer at +32, and the colour space at +0x28 (larp's `queue::Plane`).
const PRESENT_PLANE_RECORD_BYTES: u64 = 72;

/// One resolved display plane for
/// [`GraphicsContext::present_display_planes`]: a validated texture handle
/// plus the colour space from its guest plane record. Only the plane's
/// first resource is presented, mirroring larp's present, which shows each
/// plane's first resource. Source and placement are not interpreted: every
/// plane covers the whole output, as larp composes them. `token` is the
/// guest plane record's frame token (+0), carried so a successful present
/// can mark that token flipped (the present admission path records it;
/// the token is a value, not a guest pointer, so nothing writes back to
/// guest memory for it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PresentPlane {
    pub token: u64,
    pub resource: GraphicsHandle,
    pub count: u32,
    pub resources_null: bool,
    pub colour_space: u32,
}

/// One guest plane record parsed by [`parse_guest_present_planes`], before
/// the caller maps `first_resource` (a guest object pointer) to a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuestPresentPlane {
    pub token: u64,
    pub count: u32,
    pub resources_null: bool,
    pub first_resource: u64,
    pub colour_space: u32,
}

/// Index of the base plane: the first HDR10 plane, or the first plane. Under an HDR10
/// output the guest gives the interface plane first (sRGB) and the scene
/// second (HDR10 colour space), and the scene is the base the interface is
/// laid over; otherwise the caller keeps plane 0 as the base. Mirrors
/// larp's `queue::base_plane`.
pub(crate) fn present_base_plane_index(planes: &[PresentPlane]) -> Option<usize> {
    planes
        .iter()
        .position(|plane| plane.colour_space == HDR10_COLOUR_SPACE && plane.count > 0 && !plane.resources_null)
        .or_else(|| (!planes.is_empty()).then_some(0))
}

/// Parse and validate every record of a guest `PresentX` planes array.
///
/// Read only the first resource of each nonempty list. A bad list cannot
/// suppress other planes. The outer array is bounded before walking it.
pub(crate) fn parse_guest_present_planes(
    memory: &GuestMemory,
    planes: u64,
    desc: u64,
) -> Result<Vec<GuestPresentPlane>, GraphicsError> {
    fn reject(planes: u64, desc: u64, reason: &str) -> GraphicsError {
        eprintln!(
            "[PHOENIX-MULTIPLANE-PARSE-REJECT] planes={planes} desc={desc:#x} {reason}"
        );
        GraphicsError::InvalidDescriptor
    }
    if planes == 0 || planes > MAX_PRESENT_PLANES as u64 {
        return Err(reject(planes, desc, "plane count out of range"));
    }
    if desc == 0 || !desc.is_multiple_of(8) {
        return Err(reject(planes, desc, "plane array is null or unaligned"));
    }
    let bytes = planes
        .checked_mul(PRESENT_PLANE_RECORD_BYTES)
        .ok_or_else(|| reject(planes, desc, "plane array size overflow"))?;
    let bytes =
        usize::try_from(bytes).map_err(|_| reject(planes, desc, "plane array size overflow"))?;
    if !memory.can_read(desc, bytes) {
        return Err(reject(planes, desc, "plane array not readable"));
    }
    let mut parsed = Vec::with_capacity(planes as usize);
    for index in 0..planes {
        let base = desc
            .checked_add(index * PRESENT_PLANE_RECORD_BYTES)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let count_addr = base
            .checked_add(8)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let resources_addr = base
            .checked_add(16)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let colour_space_addr = base
            .checked_add(0x28)
            .ok_or_else(|| reject(planes, desc, "plane record address overflow"))?;
        let token = memory
            .read_u64(base)
            .map_err(|_| reject(planes, desc, "unreadable plane token"))?;
        let count = memory
            .read_u32(count_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane resource count"))?;
        let resources = memory
            .read_u64(resources_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane resources pointer"))?;
        let colour_space = memory
            .read_u32(colour_space_addr)
            .map_err(|_| reject(planes, desc, "unreadable plane colour space"))?;
        if count == 0 || resources == 0 || !resources.is_multiple_of(8) {
            continue;
        }
        let Ok(first_resource) = memory.read_u64(resources) else { continue };
        if first_resource == 0 || !first_resource.is_multiple_of(8) {
            continue;
        }
        parsed.push(GuestPresentPlane {
            token,
            count,
            resources_null: resources == 0,
            first_resource,
            colour_space,
        });
    }
    Ok(parsed)
}

/// Compose premultiplied RGBA8 planes into one presented frame buffer.
///
/// The base plane is copied verbatim; each overlay is then laid over the
/// accumulated frame in order, stretched over the whole output when its
/// size differs (nearest neighbour). Blending takes the overlay's colours
/// as already weighted by its alpha (source ONE, destination one minus
/// source alpha), matching larp's plane pass: a transparent overlay leaves
/// the frame unchanged and an opaque one replaces it. All dimensions are
/// bounded to the present path's 4096 limit and every buffer length is
/// checked against its declared size.
pub(crate) fn compose_present_planes(
    base_width: usize,
    base_height: usize,
    base: &[u8],
    overlays: &[(usize, usize, &[u8])],
) -> Result<Vec<u8>, GraphicsError> {
    fn expected_len(width: usize, height: usize) -> Option<usize> {
        width.checked_mul(height).and_then(|n| n.checked_mul(4))
    }
    if base_width == 0
        || base_height == 0
        || base_width > 4096
        || base_height > 4096
        || expected_len(base_width, base_height) != Some(base.len())
    {
        return Err(GraphicsError::InvalidDescriptor);
    }
    for &(width, height, pixels) in overlays {
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || expected_len(width, height) != Some(pixels.len())
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
    }
    let mut out = base.to_vec();
    for &(overlay_width, overlay_height, source) in overlays {
        for dst_y in 0..base_height {
            let src_y = dst_y * overlay_height / base_height;
            for dst_x in 0..base_width {
                let src_x = dst_x * overlay_width / base_width;
                let src_index = (src_y * overlay_width + src_x) * 4;
                let dst_index = (dst_y * base_width + dst_x) * 4;
                let alpha = u32::from(source[src_index + 3]);
                let inverse = 255 - alpha;
                for channel in 0..3 {
                    let blended = u32::from(source[src_index + channel])
                        + (u32::from(out[dst_index + channel]) * inverse + 127) / 255;
                    out[dst_index + channel] = blended.min(255) as u8;
                }
                let blended_alpha = alpha + (u32::from(out[dst_index + 3]) * inverse + 127) / 255;
                out[dst_index + 3] = blended_alpha.min(255) as u8;
            }
        }
    }
    Ok(out)
}

/// FNV-1a hash of RGBA8 pixels plus whether any pixel differs from the
/// first. Shared by the sampled FRAME-CONTENT whole-frame line and the
/// per-plane lines so both hash identically.
fn present_plane_content_hash(pixels: &[u8]) -> (u64, bool) {
    let mut hash = 0xcbf29ce484222325u64;
    let mut varied = false;
    if let Some(first) = pixels.get(..4) {
        for p in pixels.chunks_exact(4) {
            varied |= p != first;
            for &b in p {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
            }
        }
    }
    (hash, varied)
}

/// Epoch state of a plane snapshot taken at present time, relative to the
/// epoch that plane had already presented when the snapshot was taken.
/// `stale-repeat` is the bound-from-a-different-frame shape: this handle's
/// rendered epoch has not advanced since it was last presented, so the
/// snapshot re-presents an earlier frame's pixels (the correct picture
/// sitting at an intermediate while the named present resource is black).
/// A present-resolved snapshot carries its source draw's bytes, not this
/// handle's epoch, so it is never stale by this measure.
fn present_epoch_state(
    rendered_epoch: u64,
    presented_epoch: u64,
    present_resolved: bool,
) -> &'static str {
    if present_resolved {
        "resolved"
    } else if rendered_epoch > presented_epoch {
        "fresh"
    } else if presented_epoch > 0 {
        "stale-repeat"
    } else {
        "never-drawn"
    }
}

fn present_snapshot_is_stale(
    rendered_epoch: u64,
    presented_epoch: u64,
    present_resolved: bool,
) -> bool {
    present_epoch_state(rendered_epoch, presented_epoch, present_resolved) == "stale-repeat"
}

impl GraphicsContext {
    /// Install an optional native presenter invoked during explicit swapchain Present.
    pub fn set_native_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64) -> Result<(), GraphicsError> + Send + Sync + 'static,
    {
        self.set_resource_presenter(move |pixels, width, height, seq, _| {
            presenter(pixels, width, height, seq)
        });
    }

    /// Composited images have no single resource identity.
    pub fn set_resource_presenter<F>(&mut self, presenter: F)
    where
        F: Fn(&[u8], usize, usize, u64, Option<GraphicsHandle>) -> Result<(), GraphicsError>
            + Send + Sync + 'static,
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

    /// Startup-milestone counters for the scheduler's periodic snapshot:
    /// explicit presents issued (`present_sequence`, counting swapchain
    /// and multi-plane presents), pipelines admitted into this context's
    /// registries, and draws finalized by `phoenix_v36_finish_list`
    /// (the synchronous and V36-pump executors; frame-API draws are not
    /// included). Diagnostics only.
    pub fn milestone_counters(&self) -> (u64, u64, u64) {
        (
            self.present_sequence,
            self.milestone_pipelines_created,
            self.milestone_draws_total,
        )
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

    /// PresentX may advance either queue model. The pumps publish cells during
    /// a pass, even on error. Restore the entry words and prior failure flags
    /// on error without undoing completed jobs or inventing fence progress.
    pub(crate) fn pump_present_fences(
        &mut self, memory: &mut GuestMemory, cells: &[(GraphicsHandle, u64)],
    ) -> Vec<u64> {
        let mut before = Vec::with_capacity(cells.len());
        for &(_, address) in cells {
            let Ok(word) = memory.read_u64(address) else {
                eprintln!("[PresentX] unreadable fence cell {address:#x}");
                return Vec::new();
            };
            before.push((address, word));
        }
        let flags: Vec<_> = self.queues.iter()
            .filter(|(_, q)| !q.phoenix_v33_jobs.is_empty() || !q.phoenix_v36_jobs.is_empty())
            .map(|(&h, q)| (h, q.phoenix_v33_failed, q.phoenix_v36_failed)).collect();
        let first = self.phoenix_v33_pump_with_cells(memory, cells);
        let second = self.phoenix_v36_pump_with_cells(memory, cells);
        if let Err(error) = first.and(second) {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| eprintln!("[PresentX] queue pump failed: {error:?}"));
            for (handle, v33, v36) in flags {
                if let Some(q) = self.queues.get_mut(&handle) {
                    q.phoenix_v33_failed = v33;
                    q.phoenix_v36_failed = v36;
                }
            }
            for (address, word) in before {
                if memory.read_u64(address) != Ok(word)
                    && let Err(error) = memory.write_u64(address, word)
                {
                    eprintln!("[PresentX] cannot restore cell {address:#x}: {error:?}");
                }
            }
            return Vec::new();
        }
        before.into_iter().filter_map(|(addr, old)| {
            memory.read_u64(addr).is_ok_and(|value| value != old).then_some(addr)
        }).collect()
    }

    /// Sticky evidence of a completed draw. A clear alone never sets it.
    pub fn phoenix_v36_5_native_draw_presented(&self)->bool {self.phoenix_v36_5_presented_draw}

    #[cfg(test)]
    pub(crate) fn phoenix_v36_4_present_display(
        &mut self,
        queue: GraphicsHandle,
        target: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.present_display_planes(
            queue,
            &[PresentPlane {
                token: 0,
                count: 1,
                resources_null: false,
                resource: target,
                colour_space: 0,
            }],
        )
    }

    /// Present one or more guest display planes through the native
    /// presenter, composing them into a single frame buffer first.
    ///
    /// Use the latest available guest-backed RGBA8 snapshots even if the
    /// queue is suspended. Skip unusable planes. The first usable HDR10 plane
    /// is the base, otherwise use the first usable plane. Remaining planes
    /// are blended over it in the order given (see
    /// [`compose_present_planes`]). The output size is the base plane's
    /// size. Epoch and resource-state bookkeeping are evidence fields
    /// (`genuine_draw` below), not admission gates: a structurally valid
    /// plane that was never drawn or cleared on this path — or whose state
    /// word was left by a copy/resolve — is presented as-is. Rejecting it
    /// would silently re-index the admitted list and promote a later
    /// (e.g. UI-only) plane to base, the black-frame-with-subtitles shape
    /// ScarlettMac PRs #22/#23 traced to showing the wrong plane, while
    /// here the first plane is the scene and the next is the UI. Structural
    /// gates (device, guest backing, Texture2D, RGBA8, one array/mip,
    /// bounded extent, exact data length) still apply. Exception: an
    /// HDR10-selected base plane that is inadmissible presents nothing
    /// rather than promoting another plane to base (larp computes its
    /// base on every guest plane and shows nothing when that plane's
    /// resource is unknown); the SDR first-known-plane shape above is
    /// unchanged.
    /// On success every plane's presented epoch advances to its
    /// rendered epoch and its draw count since present resets, the total
    /// draw count is recorded, and a genuine draw on any plane (including
    /// a HUD plane over a clear-only transparent base) sets the sticky
    /// presented-draw evidence. A clear-only frame never sets that bit.
    ///
    /// Snapshot identity is captured when the snapshot is taken, at
    /// present time, from the handle the guest's `PresentX` plane names:
    /// backing address, rendered and already-presented epochs and draw
    /// count all come from that resource in the same read. Before
    /// presenting, each snapshot is re-verified against its handle; an
    /// epoch/backing drift re-takes the snapshot and logs it. A snapshot
    /// whose rendered epoch has not advanced past its presented epoch
    /// (`stale-repeat`: bound from a different frame, no draw into this
    /// handle since its last present) is still presented as-is — epoch
    /// state is an evidence field, not an admission gate above — but is
    /// logged as stale instead of silently, and the presented epoch
    /// never regresses to a snapshot's older rendered epoch. Under
    /// `XENORA_PHOENIX_V36_8_FRAME_CONTENT` sampled frames also log a
    /// per-plane content hash with its epoch state.
    pub(crate) fn present_display_planes(
        &mut self,
        queue: GraphicsHandle,
        planes: &[PresentPlane],
    ) -> Result<(), GraphicsError> {
        if planes.len() > MAX_PRESENT_PLANES {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.list_type != CommandListType::Direct {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let device = q.device;
        let busy = q.phoenix_v36_failed
            || q.phoenix_v33_failed
            || self.phoenix_v36_pending(queue)
            || self.phoenix_v33_pending(queue)
            || self.frame.pending_on(queue)
            || self.queues.values().any(|q| {
                q.in_flight.iter().any(|submission| {
                    planes
                        .iter()
                        .any(|plane| submission.resources.contains(&plane.resource))
                })
            });
        // Frame boundary (larp `queue::release_held_at_present`): after the
        // normal drain attempt inside the helper, held ordinary signals
        // force-apply in order even if their waits are unmet, before
        // anything is shown and regardless of plane validity — a wait is
        // not kept across frames. Only ordinary pending signals are
        // forced; V33/V36 job semantics are unchanged (see waits.rs).
        let forced = self.force_drain_pending_signals_at_present();
        if forced > 0 {
            eprintln!(
                "[PresentX] forced {forced} held ordinary fence signal(s) at present; unmet waits bypassed at frame boundary"
            );
        }
        if busy {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!("[PresentX] using available snapshots with suspended or in-flight work")
            });
        }
        struct PlaneSnapshot {
            handle: GraphicsHandle,
            width: usize,
            height: usize,
            pixels: Vec<u8>,
            draws: usize,
            rendered_epoch: u64,
            presented_epoch: u64,
            clear_epoch: u64,
            backing: u64,
            present_resolved: bool,
            content_hash: u64,
            content_varied: bool,
            genuine_draw: bool,
        }
        // Sampled like the FRAME-CONTENT block below: hashing at snapshot
        // time (before a single-plane snapshot's pixels are taken for the
        // presenter) only pays on the frames that will log it.
        let frame_content_sampled = std::env::var_os("XENORA_PHOENIX_V36_8_FRAME_CONTENT")
            .is_some_and(|v| v == "1")
            && matches!(self.present_sequence.checked_add(1), Some(seq) if seq == 1 || seq % 120 == 0);
        let now = monotonic_nanos();
        // larp selects the base on every guest plane, then shows nothing
        // when that plane's resource is not host-known (`queue::present`).
        // Record an HDR10-selected base here so the admission loop below
        // cannot silently promote another plane (the UI plane, in the
        // HDR guest order) when the HDR10 plane itself is inadmissible.
        let hdr10_base_resource = present_base_plane_index(planes)
            .and_then(|index| planes.get(index))
            .filter(|plane| {
                plane.colour_space == HDR10_COLOUR_SPACE
                    && plane.count > 0
                    && !plane.resources_null
            })
            .map(|plane| plane.resource);
        let mut snapshots = Vec::with_capacity(planes.len());
        let mut admitted = Vec::with_capacity(planes.len());
        for plane in planes {
            if plane.count == 0 || plane.resources_null
                || admitted.iter().any(|other: &PresentPlane| other.resource == plane.resource)
            {
                continue;
            }
            let Some(r) = self.resources.get(&plane.resource) else { continue };
            let w = usize::try_from(r.desc.width).map_err(|_| GraphicsError::InvalidDescriptor)?;
            let h = r.desc.height as usize;
            if r.device != device
                || r.guest_backing_addr.is_none()
                || r.desc.dimension != ResourceDimension::Texture2D
                || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                || r.desc.depth_or_array_size != 1
                || r.desc.mip_levels != 1
                || w == 0
                || h == 0
                || w > 4096
                || h > 4096
                || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(r.data.len())
            {
                continue;
            }
            admitted.push(*plane);
            let (content_hash, content_varied) = if frame_content_sampled {
                present_plane_content_hash(&r.data)
            } else {
                (0, false)
            };
            snapshots.push(PlaneSnapshot {
                handle: plane.resource,
                width: w,
                height: h,
                pixels: r.data.clone(),
                draws: r.draw_count_since_present,
                rendered_epoch: r.rendered_epoch,
                presented_epoch: r.presented_epoch,
                clear_epoch: r.phoenix_v36_4_clear_epoch,
                backing: r.guest_backing_addr.unwrap_or(0),
                present_resolved: false,
                content_hash,
                content_varied,
                genuine_draw: r.draw_count_since_present > 0
                    && r.rendered_epoch > r.presented_epoch
                    && r.last_submitted_ns <= r.last_gpu_completed_ns
                    && r.last_gpu_completed_ns <= now,
            });
        }
        if let Some(resource) = hdr10_base_resource
            && !admitted.iter().any(|plane| plane.resource == resource)
        {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                eprintln!("[PresentX] HDR10 base plane inadmissible; not promoting another plane")
            });
            return Ok(());
        }
        let planes = admitted.as_slice();
        let Some(base_index) = present_base_plane_index(planes) else { return Ok(()) };
        if self.backend_id != GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        }
        // PHOENIX_V36.8_PRESENT_RESOLVE (experimental, opt-in): the measured
        // guest shape clears the display plane (draws=0, clear_epoch>0) and
        // draws the frame into a same-geometry retained target, issuing no
        // copy/resolve call anywhere in the stream. Present the last
        // successful in-place draw's pixels for that clear-only plane,
        // consuming the association exactly once. Any validation failure
        // falls back to presenting the plane as-is.
        //
        // Identity audit: the association is a single (handle, draw_seq)
        // slot stamped by the last successful in-place draw. Taking it at
        // the first present that reaches this point — including a busy or
        // multi-plane present, which cannot apply it — stops a draw from
        // being bound to a plane presented frames later. Applying it still
        // requires the entry found by handle to carry that exact draw_seq
        // (and still be the context's latest stamped draw), on this device,
        // non-depth, format 28, same geometry, with a unique backing base
        // and token, not overlapping the plane's guest backing. Handles are
        // never reused (monotonic ids; destroy removes the entry), so a
        // destroyed source fails the lookup. Residual: writes that do not
        // stamp (other retained draw paths, clears, copies into the token)
        // are not epoch-tracked — `phoenix_v368_clear_mask` is cumulative
        // "ever cleared", so it cannot prove clear-after-draw either.
        let resolve_candidate = std::env::var_os("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE")
            .is_some_and(|v| v == "1")
            .then(|| self.phoenix_v36_8_present_source.take())
            .flatten();
        if let Some((src_handle, seq)) = resolve_candidate {
            if busy || planes.len() != 1 {
                eprintln!(
                    "[PHOENIX-V36.8-PRESENT-RESOLVE-REJECT] dst={:?} src={src_handle:?} draw_seq={seq} reason={}; presenting planes as-is (association consumed)",
                    snapshots[base_index].handle,
                    if busy {
                        "queue busy or work in flight"
                    } else {
                        "multi-plane present"
                    }
                );
            } else {
                let snapshot = &snapshots[base_index];
                let dst = snapshot.handle;
                let clear_only = snapshot.draws == 0
                    && self
                        .resources
                        .get(&dst)
                        .is_some_and(|r| r.phoenix_v36_4_clear_epoch > 0);
                let mut reject: Option<String> = None;
                let mut raw: Option<Vec<u8>> = None;
                let mut src_base = 0u64;
                let mut src_samples = 0usize;
                if !clear_only {
                    reject = Some("plane not clear-only".to_string());
                } else if src_handle == dst {
                    reject = Some("source is the presented plane".to_string());
                } else {
                    let dst_backing = self
                        .resources
                        .get(&dst)
                        .and_then(|resource| resource.guest_backing_addr);
                    let checked = self.phoenix_v16_msaa.get(&src_handle).and_then(|entry| {
                        let fmt = u32::from_le_bytes(entry.desc.clear[..4].try_into().ok()?);
                        let dst_overlap =
                            dst_backing.is_some_and(|dst_base| {
                                entry.desc.base.checked_add(entry.desc.bytes).is_some_and(
                                    |src_end| {
                                        u64::try_from(snapshot.pixels.len())
                                            .ok()
                                            .and_then(|len| dst_base.checked_add(len))
                                            .is_some_and(|dst_end| {
                                                entry.desc.base < dst_end && dst_base < src_end
                                            })
                                    },
                                )
                            });
                        (seq != 0
                            && seq == entry.phoenix_v36_8_draw_seq
                            && seq == self.phoenix_v36_8_draw_seq
                            && entry.device == device
                            && !entry.desc.depth
                            && entry.desc.base != 0
                            && entry.desc.bytes != 0
                            && !dst_overlap
                            && fmt == 28
                            && entry.desc.width == snapshot.width
                            && entry.desc.height == snapshot.height
                            && !self.phoenix_v16_msaa.iter().any(|(h, x)| {
                                *h != src_handle
                                    && x.device == device
                                    && (x.desc.base == entry.desc.base
                                        || Arc::ptr_eq(&x.token, &entry.token))
                            }))
                        .then(|| (entry.token.clone(), entry.desc.samples, entry.desc.base))
                    });
                    match checked {
                        None => {
                            reject = Some(
                                "source stale, foreign, identity, or geometry/format mismatch"
                                    .to_string(),
                            )
                        }
                        Some((token, samples, base)) => {
                            src_base = base;
                            src_samples = samples;
                            let callback = if samples > 1 {
                                self.phoenix_v368_resolve.as_ref()
                            } else {
                                self.phoenix_v369_alpha_read.as_ref()
                            };
                            match callback {
                                None => reject = Some("no token readback callback".to_string()),
                                Some(cb) => match cb(&token) {
                                    Ok(bytes) if bytes.len() == snapshot.pixels.len() => {
                                        raw = Some(bytes);
                                    }
                                    Ok(bytes) => {
                                        reject = Some(format!(
                                            "readback {} bytes != plane {} bytes",
                                            bytes.len(),
                                            snapshot.pixels.len()
                                        ))
                                    }
                                    Err(e) => reject = Some(format!("readback failed: {e:?}")),
                                },
                            }
                        }
                    }
                }
                match (raw, reject) {
                    (Some(bytes), _) => {
                        if let Some(r) = self.resources.get_mut(&dst) {
                            r.data.copy_from_slice(&bytes);
                        }
                        let snapshot = &mut snapshots[base_index];
                        let (dst_pre_hash, dst_pre_varied) =
                            (snapshot.content_hash, snapshot.content_varied);
                        snapshot.pixels = bytes.clone();
                        snapshot.draws += 1;
                        snapshot.genuine_draw = true;
                        snapshot.present_resolved = true;
                        if frame_content_sampled {
                            (snapshot.content_hash, snapshot.content_varied) =
                                present_plane_content_hash(&bytes);
                        }
                        let (src_hash, src_varied) = if frame_content_sampled {
                            (snapshot.content_hash, snapshot.content_varied)
                        } else {
                            (0, false)
                        };
                        eprintln!(
                            "[PHOENIX-V36.8-PRESENT-RESOLVE] dst={dst:?} src={src_handle:?} src_base={src_base:#x} draw_seq={seq} samples={src_samples} bytes={} src_hash={src_hash:016x} src_varied={src_varied} dst_pre_hash={dst_pre_hash:016x} dst_pre_varied={dst_pre_varied} genuine_draw=true; experimental present-time association, no guest copy/resolve call",
                            bytes.len()
                        );
                    }
                    (None, reject) => {
                        let entry_evidence = self
                            .phoenix_v16_msaa
                            .get(&src_handle)
                            .map(|entry| {
                                format!(
                                    "entry_base={:#x} entry_draw_seq={} entry_samples={}",
                                    entry.desc.base,
                                    entry.phoenix_v36_8_draw_seq,
                                    entry.desc.samples
                                )
                            })
                            .unwrap_or_else(|| "entry=absent".to_string());
                        eprintln!(
                            "[PHOENIX-V36.8-PRESENT-RESOLVE-REJECT] dst={dst:?} src={src_handle:?} draw_seq={seq} reason={} {}; presenting plane as-is",
                            reject.unwrap_or_else(|| "unknown".to_string()),
                            entry_evidence
                        )
                    }
                }
            }
        }
        // Re-verify every snapshot's identity at present time: the handle
        // the guest plane names must still carry the epoch and backing
        // captured above. A drift means the snapshot was bound from a
        // different frame than the last draw into that handle; log it and
        // re-take the snapshot rather than presenting the stale bound
        // pixels. The opt-in resolve above changes only the destination
        // bytes, never its rendered epoch or backing, so it cannot drift.
        for snapshot in &mut snapshots {
            let drifted = self.resources.get(&snapshot.handle).is_none_or(|r| {
                r.rendered_epoch != snapshot.rendered_epoch
                    || r.guest_backing_addr.unwrap_or(0) != snapshot.backing
            });
            if drifted {
                eprintln!(
                    "[PHOENIX-PRESENT-SNAPSHOT-DRIFT] handle={:?} snapshot_rendered_epoch={} snapshot_backing={:#x}; re-taking at present time",
                    snapshot.handle, snapshot.rendered_epoch, snapshot.backing
                );
                if let Some(r) = self.resources.get(&snapshot.handle) {
                    snapshot.pixels = r.data.clone();
                    snapshot.draws = r.draw_count_since_present;
                    snapshot.rendered_epoch = r.rendered_epoch;
                    snapshot.presented_epoch = r.presented_epoch;
                    snapshot.clear_epoch = r.phoenix_v36_4_clear_epoch;
                    snapshot.backing = r.guest_backing_addr.unwrap_or(0);
                    snapshot.present_resolved = false;
                    snapshot.genuine_draw = r.draw_count_since_present > 0
                        && r.rendered_epoch > r.presented_epoch
                        && r.last_submitted_ns <= r.last_gpu_completed_ns
                        && r.last_gpu_completed_ns <= now;
                    if frame_content_sampled {
                        (snapshot.content_hash, snapshot.content_varied) =
                            present_plane_content_hash(&snapshot.pixels);
                    }
                }
            }
        }
        let (width, height) = (snapshots[base_index].width, snapshots[base_index].height);
        // Single-plane presents skip compose_present_planes' base.to_vec()
        // clone (~33MB/frame at 4K): take the snapshot pixels directly.
        // The snapshot is taken after the opt-in present-resolve above, so
        // a resolved frame presents the resolved bytes; multi-plane
        // composition reads the same snapshots.
        let pixels = if snapshots.len() == 1 {
            std::mem::take(&mut snapshots[base_index].pixels)
        } else {
            let overlays: Vec<(usize, usize, &[u8])> = snapshots
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != base_index)
                .map(|(_, snapshot)| (snapshot.width, snapshot.height, snapshot.pixels.as_slice()))
                .collect();
            compose_present_planes(width, height, &snapshots[base_index].pixels, &overlays)?
        };
        let total_draws = snapshots
            .iter()
            .fold(0usize, |acc, snapshot| acc.saturating_add(snapshot.draws));
        let genuine_draw = snapshots.iter().any(|snapshot| snapshot.genuine_draw);
        let stale_planes: Vec<usize> = snapshots
            .iter()
            .enumerate()
            .filter(|(_, snapshot)| {
                present_snapshot_is_stale(
                    snapshot.rendered_epoch,
                    snapshot.presented_epoch,
                    snapshot.present_resolved,
                )
            })
            .map(|(index, _)| index)
            .collect();
        let seq = self
            .present_sequence
            .checked_add(1)
            .ok_or(GraphicsError::SubmissionFailed)?;
        self.native_presenter
            .as_ref()
            .ok_or(GraphicsError::NativeMetalRequired)?(
            &pixels,
            width,
            height,
            seq,
            (snapshots.len() == 1).then_some(snapshots[base_index].handle),
        )?;
        self.phoenix_v36_5_presented_draw |= genuine_draw;
        if std::env::var_os("XENORA_PHOENIX_V36_8_FRAME_CONTENT").is_some_and(|v| v == "1") {
            // Sampled: the serial FNV walk over a 4K frame costs tens of ms
            // on the guest thread (measured in the traced maintainer run).
            // Hash seq 1 and every 120th frame; skipped frames say so.
            if seq == 1 || seq % 120 == 0 {
                let (hash, varied) = present_plane_content_hash(&pixels);
                eprintln!(
                    "[PHOENIX-V36.8-FRAME-CONTENT] hash={hash:016x} varied_pixels={varied} draws={total_draws}"
                );
                // Per-plane identity for the sampled frame: which handle
                // actually supplied each plane, the epoch it was bound at
                // versus the epoch it had already presented, and its
                // content hash — so a correct intermediate beside a black
                // named present resource shows up as a stale-repeat plane
                // here instead of only as a black composed frame above.
                for (index, snapshot) in snapshots.iter().enumerate() {
                    let epoch_state = present_epoch_state(
                        snapshot.rendered_epoch,
                        snapshot.presented_epoch,
                        snapshot.present_resolved,
                    );
                    eprintln!(
                        "[PHOENIX-V36.8-FRAME-CONTENT-PLANE] seq={seq} plane={index} handle={:?} backing={:#x} rendered_epoch={} presented_epoch={} draws={} clear_epoch={} epoch_state={epoch_state} hash={:016x} varied_pixels={}",
                        snapshot.handle,
                        snapshot.backing,
                        snapshot.rendered_epoch,
                        snapshot.presented_epoch,
                        snapshot.draws,
                        snapshot.clear_epoch,
                        snapshot.content_hash,
                        snapshot.content_varied,
                    );
                    if epoch_state == "stale-repeat" {
                        eprintln!(
                            "[PHOENIX-PRESENT-STALE-EPOCH] seq={seq} plane={index} handle={:?} rendered_epoch={} presented_epoch_at_snapshot={} draws={} clear_epoch={}; no draw into this handle since its last present, presenting the already-presented epoch",
                            snapshot.handle,
                            snapshot.rendered_epoch,
                            snapshot.presented_epoch,
                            snapshot.draws,
                            snapshot.clear_epoch,
                        );
                    }
                }
            } else {
                eprintln!(
                    "[PHOENIX-V36.8-FRAME-CONTENT] hash=sampled-skip varied_pixels=unknown draws={total_draws}"
                );
            }
        }
        // Per-present stderr line: sampled like FRAME-CONTENT above so
        // untraced steady-state presenting pays no formatting/IO cost.
        if seq == 1 || seq % 120 == 0 {
            eprintln!(
                "[PHOENIX-V36.5-FRAME-EVIDENCE] sequence={seq} genuine_draw={genuine_draw} draws={total_draws} stale_epoch_planes={stale_planes:?}"
            );
        }
        for snapshot in &snapshots {
            let r = self
                .resources
                .get_mut(&snapshot.handle)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            // Monotonic: a stale-repeat snapshot must not regress the
            // presented epoch below the last epoch actually presented.
            if snapshot.rendered_epoch > r.presented_epoch {
                r.presented_epoch = snapshot.rendered_epoch;
            }
            r.draw_count_since_present = 0;
        }
        self.present_sequence = seq;
        if let Ok(mut pres) = self.last_presentation.lock() {
            pres.width = width;
            pres.height = height;
            pres.pixels = pixels;
            pres.frame_index = seq;
            pres.draw_count = total_draws;
            pres.backend = Some(self.backend_id);
        }
        eprintln!(
            "[PHOENIX-MULTIPLANE-PRESENTED] seq={seq} planes={} base={base_index} size={width}x{height} draws={total_draws}",
            planes.len()
        );
        eprintln!(
            "[PHOENIX-V36.4-PRESENTED] seq={seq} target={:?} size={width}x{height} draws={total_draws}; explicit guest planes",
            snapshots[base_index].handle
        );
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
        // Frame boundary, as in present_display_planes (larp
        // `queue::release_held_at_present`): a real present (not the
        // TEST probe above) force-applies held ordinary signals after
        // the normal drain attempt, bypassing unmet waits.
        let forced = self.force_drain_pending_signals_at_present();
        if forced > 0 {
            eprintln!(
                "[PresentX] forced {forced} held ordinary fence signal(s) at present; unmet waits bypassed at frame boundary"
            );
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
            let fresh_draw =
                res.rendered_epoch > res.presented_epoch && res.draw_count_since_present > 0;
            if !fresh_draw && !res.explicit_clear_since_present {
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
            native_presenter(&pixels, width, height, next_seq, Some(buf_handle))?;
        }
        let mut hasher = Sha256::new();
        hasher.update(&pixels);
        let digest: [u8; 32] = hasher.finalize().into();
        let presented_ns = monotonic_nanos().max(gpu_completed_ns);
        {
            let res = self.resources.get_mut(&buf_handle).unwrap();
            res.explicit_clear_since_present = false;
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

#[cfg(test)]
mod multiplane_present_tests {
    use super::*;

    fn presentable_plane(
        g: &mut GraphicsContext,
        device: GraphicsHandle,
        backing: u64,
        width: u64,
        height: u32,
        pixels: &[u8],
        rendered_epoch: u64,
        clear_epoch: u64,
        draws: usize,
    ) -> GraphicsHandle {
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width,
                    height,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, backing).unwrap();
        let resource = g.resources.get_mut(&handle).unwrap();
        assert_eq!(resource.data.len(), pixels.len());
        resource.data.copy_from_slice(pixels);
        resource.rendered_epoch = rendered_epoch;
        resource.phoenix_v36_4_clear_epoch = clear_epoch;
        resource.draw_count_since_present = draws;
        resource.last_submitted_ns = 1;
        resource.last_gpu_completed_ns = 1;
        handle
    }

    fn capturing_presenter(
        g: &mut GraphicsContext,
    ) -> Arc<Mutex<Vec<(Vec<u8>, usize, usize, u64)>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        g.set_native_presenter(move |pixels, width, height, sequence| {
            captured
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence));
            Ok(())
        });
        seen
    }

    #[test]
    fn compose_blends_premultiplied_overlays_in_order() {
        // A transparent overlay leaves the base unchanged.
        assert_eq!(
            compose_present_planes(1, 1, &[10, 20, 30, 255], &[(1, 1, &[0, 0, 0, 0])]).unwrap(),
            vec![10, 20, 30, 255]
        );
        // An opaque overlay replaces the base.
        assert_eq!(
            compose_present_planes(1, 1, &[10, 20, 30, 255], &[(1, 1, &[200, 100, 50, 255])])
                .unwrap(),
            vec![200, 100, 50, 255]
        );
        // Premultiplied half-alpha overlay: colour adds over
        // dst * (1 - alpha), so r = 50 + 100*127/255 = 100, g = b = 50,
        // a = 128 + 255*127/255 = 255 (rounded integer blend).
        assert_eq!(
            compose_present_planes(1, 1, &[100, 100, 100, 255], &[(1, 1, &[50, 0, 0, 128])])
                .unwrap(),
            vec![100, 50, 50, 255]
        );
        // Order matters: opaque red first, then premultiplied half-blue
        // over it gives r = 255*127/255 = 127, b = 255.
        assert_eq!(
            compose_present_planes(
                1,
                1,
                &[0, 0, 0, 255],
                &[(1, 1, &[255, 0, 0, 255]), (1, 1, &[0, 0, 255, 128])],
            )
            .unwrap(),
            vec![127, 0, 255, 255]
        );
    }

    #[test]
    fn compose_stretches_overlays_over_the_whole_base() {
        // A 1x1 opaque overlay fills a 2x2 base.
        assert_eq!(
            compose_present_planes(
                2,
                2,
                &[10, 10, 10, 255].repeat(4).as_slice(),
                &[(1, 1, &[200, 200, 200, 255])],
            )
            .unwrap(),
            vec![200, 200, 200, 255].repeat(4)
        );
        // A wider overlay is sampled nearest-neighbour over the base:
        // dst x 0,1 map to src x 0,2 of a 4-wide overlay.
        let overlay: Vec<u8> = [1u8, 2, 3, 4]
            .iter()
            .flat_map(|&v| [v, v, v, 255])
            .collect();
        assert_eq!(
            compose_present_planes(2, 1, &[0, 0, 0, 255].repeat(2).as_slice(), &[(4, 1, &overlay)])
                .unwrap(),
            vec![1, 1, 1, 255, 3, 3, 3, 255]
        );
    }

    #[test]
    fn compose_rejects_mismatched_buffers() {
        assert_eq!(
            compose_present_planes(2, 2, &[0; 15], &[]),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            compose_present_planes(1, 1, &[0; 4], &[(2, 2, &[0; 15])]),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            compose_present_planes(0, 1, &[], &[]),
            Err(GraphicsError::InvalidDescriptor)
        );
    }

    #[test]
    fn base_plane_is_the_first_hdr10_plane() {
        let plane = |colour_space| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space,
        };
        assert_eq!(present_base_plane_index(&[]), None);
        assert_eq!(present_base_plane_index(&[plane(0)]), Some(0));
        assert_eq!(present_base_plane_index(&[plane(0), plane(12)]), Some(1));
        assert_eq!(
            present_base_plane_index(&[plane(12), plane(12)]),
            Some(0)
        );
        // The HDR10 pick requires a nonempty resource list, mirroring
        // larp's base-plane predicate; otherwise fall back to plane 0.
        let hdr10_no_resources = PresentPlane {
            token: 0,
            count: 0,
            resources_null: false,
            resource: GraphicsHandle::NULL,
            colour_space: HDR10_COLOUR_SPACE,
        };
        let hdr10_null_resources = PresentPlane {
            token: 0,
            count: 1,
            resources_null: true,
            resource: GraphicsHandle::NULL,
            colour_space: HDR10_COLOUR_SPACE,
        };
        assert_eq!(
            present_base_plane_index(&[plane(0), hdr10_no_resources, plane(12)]),
            Some(2)
        );
        assert_eq!(
            present_base_plane_index(&[plane(0), hdr10_null_resources]),
            Some(0)
        );
        assert_eq!(present_base_plane_index(&[hdr10_no_resources]), Some(0));
    }

    #[test]
    fn parse_reads_every_plane_record() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x1000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        // Plane 0 at 0x10000: token, one resource, sRGB colour space.
        memory.write_u64(0x10000, 0xaa).unwrap();
        memory.write_u32(0x10008, 1).unwrap();
        memory.write_u64(0x10010, 0x10100).unwrap();
        memory.write_u32(0x10028, 0).unwrap();
        // Plane 1 at 0x10048: token, two resources, HDR10 colour space.
        memory.write_u64(0x10048, 0xbb).unwrap();
        memory.write_u32(0x10050, 2).unwrap();
        memory.write_u64(0x10058, 0x10108).unwrap();
        memory.write_u32(0x10070, HDR10_COLOUR_SPACE).unwrap();
        memory.write_u64(0x10100, 0x20000).unwrap();
        memory.write_u64(0x10108, 0x21000).unwrap();

        assert_eq!(
            parse_guest_present_planes(&memory, 2, 0x10000).unwrap(),
            vec![
                GuestPresentPlane {
                    token: 0xaa,
                    count: 1,
                    resources_null: false,
                    first_resource: 0x20000,
                    colour_space: 0,
                },
                GuestPresentPlane {
                    token: 0xbb,
                    count: 2,
                    resources_null: false,
                    first_resource: 0x21000,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ]
        );
        assert!(parse_guest_present_planes(&memory, 0, 0x10000).is_err());
        assert!(parse_guest_present_planes(&memory, 9, 0x10000).is_err());
        assert!(parse_guest_present_planes(&memory, 1, 0x10004).is_err());
        assert!(parse_guest_present_planes(&memory, 1, 0x30000).is_err());
        // An empty plane leaves later records intact.
        memory.write_u32(0x10008, 0).unwrap();
        assert!(parse_guest_present_planes(&memory, 1, 0x10000).unwrap().is_empty());
        assert_eq!(parse_guest_present_planes(&memory, 2, 0x10000).unwrap()[0].first_resource, 0x21000);
    }

    #[test]
    fn same_extent_planes_keep_identity_and_composites_have_none() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let a = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 1, 0, 1);
        let b = presentable_plane(&mut g, device, 0x20000, 2, 2, &[255; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        g.set_resource_presenter(move |_, _, _, seq, resource| {
            assert_eq!(resource, [Some(a), Some(b), None][seq as usize - 1]);
            Ok(())
        });
        let plane = |resource| PresentPlane { token: 0, resource, count: 1, resources_null: false, colour_space: 0 };
        g.present_display_planes(queue, &[plane(a)]).unwrap();
        g.present_display_planes(queue, &[plane(b)]).unwrap();
        g.present_display_planes(queue, &[plane(a), plane(b)]).unwrap();
        assert_eq!(g.present_sequence, 3);
    }

    #[test]
    fn present_composes_a_hud_over_a_transparent_base() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        // Plane 0 alone is transparent black (clear-only, never drawn);
        // the HUD plane carries the picture.
        let base = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 0, 1, 0);
        let hud_pixels: Vec<u8> = [200, 30, 10, 255].repeat(4);
        let hud = presentable_plane(&mut g, device, 0x20000, 2, 2, &hud_pixels, 1, 0, 2);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: base,
                    colour_space: 0,
                },
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: hud,
                    colour_space: 0,
                },
            ],
        )
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(hud_pixels.clone(), 2, 2, 1)]);
        assert!(g.phoenix_v36_5_native_draw_presented());
        assert_eq!(g.present_sequence, 1);
        assert_eq!(g.resources[&base].presented_epoch, 0);
        assert_eq!(g.resources[&base].draw_count_since_present, 0);
        assert_eq!(g.resources[&hud].presented_epoch, 1);
        assert_eq!(g.resources[&hud].draw_count_since_present, 0);
        let presentation = g.last_presentation.lock().unwrap();
        assert_eq!(presentation.pixels, hud_pixels);
        assert_eq!(presentation.draw_count, 2);
    }

    #[test]
    fn present_honours_the_hdr10_base_plane() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        // Guest order: interface plane first, HDR10 scene second. The
        // scene is the base; the interface is laid over it.
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        let mut ui_pixels = vec![0, 0, 0, 0].repeat(2);
        ui_pixels.extend([100, 110, 120, 255].repeat(2));
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &ui_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: ui,
                    colour_space: 0,
                },
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: scene,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
        )
        .unwrap();

        let mut expected = vec![10, 20, 30, 255].repeat(2);
        expected.extend([100, 110, 120, 255].repeat(2));
        assert_eq!(*seen.lock().unwrap(), vec![(expected, 2, 2, 1)]);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        assert_eq!(g.resources[&ui].presented_epoch, 1);
        assert_eq!(g.resources[&scene].draw_count_since_present, 0);
        assert_eq!(g.resources[&ui].draw_count_since_present, 0);
    }

    #[test]
    fn present_does_not_promote_ui_when_hdr10_scene_plane_inadmissible() {
        // HDR guest order (larp `queue::base_plane`): interface plane
        // first (sRGB), HDR10 scene second. If the HDR10 scene plane is
        // not admitted here, larp shows nothing; promoting the admitted
        // interface plane would present black with only the UI on it
        // (the ScarlettMac PR #22/#23 failure shape) and would consume
        // its presented epoch as if a real frame had been shown.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: ui,
                    colour_space: 0,
                },
                PresentPlane {
                    token: 0,
                    count: 1,
                    resources_null: false,
                    resource: GraphicsHandle::NULL,
                    colour_space: HDR10_COLOUR_SPACE,
                },
            ],
        )
        .unwrap();

        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
        assert_eq!(g.resources[&ui].presented_epoch, 0);
        assert_eq!(g.resources[&ui].draw_count_since_present, 1);
        assert!(!g.phoenix_v36_5_native_draw_presented());
    }

    #[test]
    fn present_still_shows_first_known_plane_in_sdr_when_first_is_unknown() {
        // SDR counterpart (ScarlettMac PR #23, "the first plane with a
        // known resource"): no HDR10 plane is selected, so an unknown
        // first plane does not block the known scene plane behind it.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL), plane(scene)])
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
    }

    #[test]
    fn present_keeps_never_drawn_first_plane_as_base() {
        // Series S shape from ScarlettMac PRs #22/#23: plane 0 is the
        // scene, plane 1 is the UI over black. If plane 0 is dropped for
        // having no rendered/clear epoch on this path (or for a state
        // word left by a copy), plane 1 becomes the base and the frame
        // is black with only the UI on it. Present plane 0 as-is.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 0, 0, 0);
        g.resources.get_mut(&scene).unwrap().state = ResourceStates::COPY_SOURCE;
        let ui = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene), plane(ui)]).unwrap();

        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.resources[&scene].presented_epoch, 0);
        assert_eq!(g.resources[&ui].presented_epoch, 1);
    }

    #[test]
    fn present_skips_unusable_planes_and_snapshots_suspended_queues() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g.create_command_queue(device, CommandListType::Direct).unwrap();
        let base = presentable_plane(&mut g, device, 0x10000, 2, 2, &[9; 16], 1, 0, 1);
        let unrendered = presentable_plane(&mut g, device, 0x20000, 2, 2, &[0; 16], 0, 0, 0);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[]).unwrap();
        // An unknown handle is skipped; a never-drawn guest-backed plane
        // is presented as-is rather than dropped (dropping it here would
        // re-index later planes into the base slot).
        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL)]).unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(g.present_sequence, 0);
        g.present_display_planes(queue, &[plane(GraphicsHandle::NULL), plane(unrendered)]).unwrap();
        assert_eq!(seen.lock().unwrap()[0].0, vec![0; 16]);
        assert_eq!(g.present_sequence, 1);
        assert!(!g.phoenix_v36_5_native_draw_presented());
        g.present_display_planes(queue, &[plane(unrendered), plane(base), plane(base)]).unwrap();
        assert_eq!(seen.lock().unwrap()[1].0, vec![9; 16]);
        let q = g.queues.get_mut(&queue).unwrap();
        q.phoenix_v33_failed = true;
        q.phoenix_v36_jobs.push_back(PhoenixV36Job::Wait { fence: GraphicsHandle::NULL, value: 1 });
        g.present_display_planes(queue, &[plane(base)]).unwrap();
        assert_eq!(g.present_sequence, 3);
        assert_eq!(seen.lock().unwrap()[2].0, vec![9; 16]);
        assert!(g.phoenix_v36_pending(queue));
    }

    #[test]
    fn present_pumps_publish_changes_and_restore_cells_on_failure() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let fence = g.create_fence(d, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let cells = [(fence, 0x10000)];
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v33_jobs
            .push_back(PhoenixV33Job::Signal { fence, value: 2 });
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v36_jobs
            .push_back(PhoenixV36Job::Signal { fence, value: 3 });
        assert_eq!(g.pump_present_fences(&mut m, &cells), vec![0x10000]);
        assert_eq!(m.read_u64(0x10000).unwrap(), 3);
        assert!(g.pump_present_fences(&mut m, &cells).is_empty());
        m.write_u64(0x10000, 1).unwrap();
        g.queues
            .get_mut(&q)
            .unwrap()
            .phoenix_v36_jobs
            .push_back(PhoenixV36Job::Wait {
                fence: GraphicsHandle::NULL,
                value: 4,
            });
        assert!(g.pump_present_fences(&mut m, &cells).is_empty());
        assert_eq!(m.read_u64(0x10000).unwrap(), 1);
        assert!(!g.queues[&q].phoenix_v36_failed);
    }

    #[test]
    fn present_forces_held_ordinary_signals_behind_unmet_wait() {
        // Frame-boundary shortcut (larp `queue::release_held_at_present`):
        // a present force-applies ordinary signals held behind an unmet
        // wait, so the signal does not survive across frames; the wait's
        // producer value itself is not invented.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);

        let scene_pixels: Vec<u8> = [10, 20, 30, 255].repeat(4);
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &scene_pixels, 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);

        g.present_display_planes(
            queue,
            &[PresentPlane {
                token: 0,
                count: 1,
                resources_null: false,
                resource: scene,
                colour_space: 0,
            }],
        )
        .unwrap();

        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert_eq!(g.fence_completed_value(gate).unwrap(), 0);
        assert_eq!(*seen.lock().unwrap(), vec![(scene_pixels, 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        g.destroy_fence(out).unwrap();
    }

    #[test]
    fn present_epoch_state_classifies_stale_repeat_snapshots() {
        // Fresh draw since last present: rendered advanced past presented.
        assert_eq!(present_epoch_state(6, 5, false), "fresh");
        assert!(!present_snapshot_is_stale(6, 5, false));
        // Bound from a different frame: presented epoch already reached
        // (or passed) the rendered epoch — no draw into this handle
        // since its last present.
        assert_eq!(present_epoch_state(5, 5, false), "stale-repeat");
        assert!(present_snapshot_is_stale(5, 5, false));
        assert_eq!(present_epoch_state(2, 5, false), "stale-repeat");
        assert!(present_snapshot_is_stale(2, 5, false));
        // Never drawn on this path: distinct from a repeat, and not stale.
        assert_eq!(present_epoch_state(0, 0, false), "never-drawn");
        assert!(!present_snapshot_is_stale(0, 0, false));
        // Present-resolved bytes come from the stamped source draw, not
        // this handle's epoch, so an equal epoch is not stale.
        assert_eq!(present_epoch_state(5, 5, true), "resolved");
        assert!(!present_snapshot_is_stale(5, 5, true));
    }

    #[test]
    fn present_plane_hash_distinguishes_content() {
        let black = present_plane_content_hash(&[0; 16]);
        let other = present_plane_content_hash(&[0, 0, 0, 255].repeat(4));
        assert_eq!(black, present_plane_content_hash(&[0; 16]));
        assert_ne!(black.0, other.0);
        assert!(!black.1);
        assert!(other.1);
        assert_eq!(present_plane_content_hash(&[]), (0xcbf29ce484222325, false));
    }

    #[test]
    fn present_stale_epoch_snapshot_does_not_regress_presented_epoch() {
        // A plane whose snapshot rendered epoch is behind the epoch it
        // already presented (stale-repeat) is still presented as-is —
        // epoch state is evidence, not an admission gate — but committing
        // it must not regress presented_epoch to the older snapshot epoch.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &[30; 16], 2, 0, 0);
        g.resources.get_mut(&scene).unwrap().presented_epoch = 5;
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        // Presented as-is (no silent drop, no plane promotion) ...
        assert_eq!(*seen.lock().unwrap(), vec![(vec![30u8; 16], 2, 2, 1)]);
        assert_eq!(g.present_sequence, 1);
        // ... but the presented epoch stays at 5, never regresses to 2.
        assert_eq!(g.resources[&scene].presented_epoch, 5);
        assert_eq!(g.resources[&scene].draw_count_since_present, 0);
        assert!(!g.phoenix_v36_5_native_draw_presented());
    }

    #[test]
    fn present_repeat_of_same_epoch_keeps_presented_epoch() {
        // First present consumes epoch 1; a second PresentX naming the
        // same handle with no intervening draw re-presents that epoch
        // (classified stale-repeat for the sampled logs) and the
        // presented epoch remains 1 rather than churning.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let scene = presentable_plane(&mut g, device, 0x10000, 2, 2, &[7; 16], 1, 0, 1);
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };

        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        g.present_display_planes(queue, &[plane(scene)]).unwrap();
        assert_eq!(g.present_sequence, 2);
        assert_eq!(g.resources[&scene].presented_epoch, 1);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    static PRESENT_RESOLVE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn present_resolve_setup() -> (
        GraphicsContext,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        g.set_phoenix_v16_msaa_factory(|_, alias| {
            Ok(alias.cloned().unwrap_or_else(|| Arc::new(123u32)))
        });
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&28u32.to_le_bytes());
        let src = g
            .create_phoenix_v16_msaa(
                device,
                PhoenixV16MsaaDesc {
                    base: 0x300000,
                    bytes: 4096,
                    width: 2,
                    height: 2,
                    samples: 1,
                    mip_levels: 1,
                    depth: false,
                    clear,
                },
            )
            .unwrap();
        // Clear-only display plane: never drawn, cleared once.
        let dst = presentable_plane(&mut g, device, 0x10000, 2, 2, &[0; 16], 0, 1, 0);
        g.set_phoenix_v369_alpha_read(|_| Ok(vec![77u8; 16]));
        g.backend_id = GraphicsBackendId::MetalNative;
        (g, queue, dst, src)
    }

    #[test]
    fn present_resolve_binds_only_the_stamped_current_source() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        // Matching stamp: the source bytes replace the clear-only plane.
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(vec![77u8; 16], 2, 2, 1)]);
        assert!(g.phoenix_v36_8_present_source.is_none());
        assert!(g.phoenix_v36_5_native_draw_presented());

        // Stale stamp: stored seq no longer matches the entry's draw seq,
        // so the plane presents as-is and the association is consumed.
        // (Reset the plane bytes the successful resolve copied in, as the
        // guest's next clear would.)
        g.resources
            .get_mut(&dst)
            .unwrap()
            .data
            .copy_from_slice(&[0; 16]);
        g.phoenix_v36_8_present_source = Some((src, 999));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(seen.lock().unwrap()[1].0, vec![0u8; 16]);

        // Superseded stamp: entry seq matches the stored seq but a later
        // stamped draw exists, so the source is no longer the latest draw.
        g.phoenix_v36_8_draw_seq = 9;
        g.phoenix_v36_8_present_source = Some((src, 5));
        g.present_display_planes(queue, &[plane(dst)]).unwrap();
        assert_eq!(seen.lock().unwrap()[2].0, vec![0u8; 16]);
        assert!(g.phoenix_v36_8_present_source.is_none());
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
    }

    #[test]
    fn present_resolve_association_is_consumed_by_a_multiplane_present() {
        let _guard = PRESENT_RESOLVE_ENV_LOCK.lock().unwrap();
        let (mut g, queue, dst, src) = present_resolve_setup();
        let device = g.resources[&dst].device;
        let hud = presentable_plane(&mut g, device, 0x20000, 2, 2, &[200u8; 16], 1, 0, 1);
        let seen = capturing_presenter(&mut g);
        let plane = |resource| PresentPlane {
            token: 0,
            count: 1,
            resources_null: false,
            resource,
            colour_space: 0,
        };
        g.phoenix_v36_8_draw_seq = 5;
        g.phoenix_v16_msaa
            .get_mut(&src)
            .unwrap()
            .phoenix_v36_8_draw_seq = 5;
        g.phoenix_v36_8_present_source = Some((src, 5));
        unsafe { std::env::set_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE", "1") };

        // A multi-plane present cannot apply the single-plane resolve; the
        // stamp must expire here instead of binding a later present.
        g.present_display_planes(queue, &[plane(dst), plane(hud)])
            .unwrap();
        unsafe { std::env::remove_var("XENORA_PHOENIX_V36_8_PRESENT_RESOLVE") };
        assert!(g.phoenix_v36_8_present_source.is_none());
        assert_eq!(*seen.lock().unwrap(), vec![(vec![200u8; 16], 2, 2, 1)]);
    }
}
