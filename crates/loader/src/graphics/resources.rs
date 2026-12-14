/// Plane addresses already logged by `feed_bink_plane` (entry, bound and
/// unresolved outcomes are logged once per address per process). Bounded:
/// past the cap, further addresses are fed without logging.
static BINK_FEED_ENTRY_LOGGED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
static BINK_FEED_BOUND_LOGGED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
static BINK_FEED_UNRESOLVED_LOGGED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
const BINK_FEED_LOG_CAP: usize = 1024;

fn bink_feed_log_once(
    registry: &std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u64>>>,
    address: u64,
) -> bool {
    let mut seen = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    seen.len() < BINK_FEED_LOG_CAP && seen.insert(address)
}

impl GraphicsContext {
    /// Create command allocator (`ID3D12Device::CreateCommandAllocator`).
    pub fn create_command_allocator(
        &mut self,
        device: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let handle = self.allocate_handle();
        self.allocators.insert(
            handle,
            GraphicsCommandAllocator {
                handle,
                device,
                list_type,
                is_reset: true,
            },
        );
        Ok(handle)
    }

    /// Create command list (`ID3D12Device::CreateCommandList`).
    pub fn create_command_list(
        &mut self,
        device: GraphicsHandle,
        allocator: GraphicsHandle,
        list_type: CommandListType,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let alloc = self
            .allocators
            .get(&allocator)
            .ok_or(GraphicsError::InvalidAllocatorHandle)?;
        if alloc.list_type != list_type || alloc.device != device {
            return Err(GraphicsError::InvalidAllocatorHandle);
        }

        let handle = self.allocate_handle();
        self.command_lists.insert(
            handle,
            GraphicsCommandList {
                handle,
                device,
                allocator,
                list_type,
                is_recording: true,
                commands: Vec::new(),
            },
        );
        if let Some(alloc) = self.allocators.get_mut(&allocator) {
            alloc.is_reset = false;
        }
        Ok(handle)
    }

    /// Whether a command allocator has been reset and is reusable.
    pub fn allocator_is_reset(&self, allocator: GraphicsHandle) -> Result<bool, GraphicsError> {
        self.allocators
            .get(&allocator)
            .map(|allocator| allocator.is_reset)
            .ok_or(GraphicsError::InvalidAllocatorHandle)
    }

    /// Create committed resource (Buffer or Texture).
    /// Whether any completed GPU work has produced this resource's contents:
    /// a genuine draw, an explicit clear, or a completed presentation. Such
    /// a resource's bytes live in the host shadow, so a guest address must
    /// never be substituted for them after the fact.
    pub(crate) fn resource_is_render_produced(res: &GraphicsResource) -> bool {
        res.rendered_epoch > 0
            || res.presented_epoch > 0
            || res.draw_count_since_present > 0
            || res.explicit_clear_since_present
            || res.phoenix_v36_4_clear_epoch > 0
    }

    /// Bind a proven guest data address to an ordinary texture so sampled
    /// reads live-read guest memory (see `read_resource`) instead of copying
    /// the creation-time shadow. This is the single proof gate for every
    /// binding source; callers must supply an address they have already
    /// validated as the texture's data home:
    ///
    /// - placed heap offset: the resource was placed into a guest heap range
    ///   whose base is `address`;
    /// - borrowed standard texture: the view description names `address`
    ///   and the span was verified live before this call;
    /// - CLXVI arena allocation: `address` came from the guest allocator
    ///   callback (see `clxvi_bind_guest_backing`).
    ///
    /// Proof is enforced here, with no environment gate: the resource must
    /// be an unbound 2D texture, `address` must satisfy `alignment`
    /// (a power of two, at least 16) and fit the whole shadow, the resource
    /// must not be render-produced, and the span must not alias any other
    /// live guest-backed resource or placed-registry span. Binding a
    /// render-produced resource is refused so GPU-drawn contents are never
    /// replaced by a stale or unrelated guest read.
    pub(crate) fn bind_proven_guest_backing(
        &mut self,
        resource: GraphicsHandle,
        address: u64,
        alignment: u64,
    ) -> Result<(), GraphicsError> {
        let (len, _device) = {
            let res = self
                .resources
                .get(&resource)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.desc.dimension != ResourceDimension::Texture2D
                || res.guest_backing_addr.is_some()
            {
                return Err(GraphicsError::Unsupported(
                    "proven backing: not an unbound texture",
                ));
            }
            if Self::resource_is_render_produced(res) {
                return Err(GraphicsError::Unsupported(
                    "proven backing: render-produced resource",
                ));
            }
            (res.data.len() as u64, res.device)
        };
        if address == 0
            || !alignment.is_power_of_two()
            || alignment < 16
            || address % alignment != 0
        {
            return Err(GraphicsError::Unsupported(
                "proven backing: address alignment",
            ));
        }
        let end = address
            .checked_add(len)
            .ok_or(GraphicsError::InvalidGpuAddress)?;
        for other in self.resources.values() {
            if other.handle == resource {
                continue;
            }
            if let Some(base) = other.guest_backing_addr {
                let other_end = base
                    .checked_add(other.shadow_len)
                    .ok_or(GraphicsError::InvalidGpuAddress)?;
                if address < other_end && base < end {
                    return Err(GraphicsError::Unsupported(
                        "proven backing: aliases live guest backing",
                    ));
                }
            }
        }
        for entry in self.phoenix_v16_msaa.values() {
            let placed_end = entry.desc.base.saturating_add(entry.desc.bytes);
            if address < placed_end && entry.desc.base < end {
                return Err(GraphicsError::Unsupported(
                    "proven backing: aliases placed guest backing",
                ));
            }
        }
        {
            let res = self
                .resources
                .get_mut(&resource)
                .expect("resource checked above");
            res.guest_backing_addr = Some(address);
            res.guest_borrowed = true;
            // Sampled reads of a guest-backed resource live-read guest
            // memory (see `read_resource_with_backing`), so the host
            // shadow copy is dead weight: drop it and keep only the
            // logical length. Sync `shadow_len` to the actual shadow
            // bytes first: the borrowed-standard creation path replaces
            // `data` with tiled backing after creation, so the current
            // `data.len()` (== `len` above), not the creation-time
            // `shadow_len`, is the proven guest span.
            res.shadow_len = len;
            res.data.clear();
            res.data.shrink_to_fit();
        }
        self.bump_range_table_version();
        Ok(())
    }

    /// End a borrowed texture's claim on guest addresses without destroying
    /// the texture.
    ///
    /// PHOENIX_V86: `destroy_resource` cannot be used here. The guest wrote
    /// descriptor slots that still reference the borrowed texture, so a
    /// destroy is refused with `ResourceLifetimeViolation` and the claim
    /// stays in place — measured in record 76/77, where the splash borrow at
    /// `0x1c5abf0000` survived a placement over that VA and the placement
    /// was refused. The guest has reclaimed the span (placements are
    /// exclusive), so the mirrored bytes are gone by definition. The handle
    /// stays valid for the descriptors already pointing at it, and its
    /// shadow is materialised so later reads see a full-size (zero) surface
    /// instead of an empty one.
    pub(crate) fn revoke_guest_borrow(&mut self, resource: GraphicsHandle) {
        {
            let Some(res) = self.resources.get_mut(&resource) else {
                return;
            };
            if !res.guest_borrowed {
                return;
            }
            res.guest_backing_addr = None;
            res.guest_borrowed = false;
            res.materialize_shadow();
        }
        self.address_r8_resources.retain(|&h| h != resource);
        self.bump_range_table_version();
    }

    /// The guest base of a whole-resource GPU-address mapping, when exactly
    /// one reservation maps this unbound, never-render-produced texture at
    /// offset 0 over its full shadow length. Any partial, duplicate or
    /// render-produced mapping is unproven and resolves to `None`, leaving
    /// sampled reads on the host shadow.
    pub(crate) fn proven_mapped_guest_backing(&self, resource: GraphicsHandle) -> Option<u64> {
        let res = self.resources.get(&resource)?;
        if res.desc.dimension != ResourceDimension::Texture2D
            || res.guest_backing_addr.is_some()
            || Self::resource_is_render_produced(res)
        {
            return None;
        }
        let mut found: Option<u64> = None;
        for range in self.gpu_addresses.ranges.values() {
            let Some((mapped, offset)) = range.mapped else {
                continue;
            };
            if mapped != resource
                || range.device != res.device
                || offset != 0
                || range.size != res.shadow_len
            {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some(range.base);
        }
        found
    }

    /// The effective guest backing of a resource: its bound
    /// `guest_backing_addr` when present, else a proven whole-resource
    /// GPU-address mapping. This is the single definition shared by
    /// the sampled live-read, the film classification, guest-write
    /// epoch accounting and the sampled freshness key, so a
    /// CPU-written plane is covered identically whichever proof
    /// source established it.
    pub(crate) fn effective_guest_backing_addr(&self, resource: GraphicsHandle) -> Option<u64> {
        self.resources
            .get(&resource)
            .and_then(|res| res.guest_backing_addr)
            .or_else(|| self.proven_mapped_guest_backing(resource))
    }

    // Associate an already validated guest allocation with a texture shadow.
    // This does not implement GPU tiling or coherent native Metal storage.
    // The CLXVI arena returns 64 KiB-aligned allocations only, so its proof
    // alignment is 65536; the shared proof gate above carries the rest.
    pub(crate) fn clxvi_bind_guest_backing(
        &mut self,
        resource: GraphicsHandle,
        address: u64,
    ) -> Result<(), GraphicsError> {
        self.bind_proven_guest_backing(resource, address, 65536)
    }

    /// Feed one Bink writeback plane address: when an exact-base GPU
    /// reservation at `address` maps (offset 0) a single-mip Texture2D
    /// with format R8/RGBA8 that has no proven guest backing, the
    /// reservation size is exactly the Block4KBS tiled size for its
    /// extent, and the whole span is readable in `memory`, record
    /// `SwizzleMode::Block4KBS`, grow the logical shadow to the range
    /// size, and bind the plane buffer as proven guest backing (16-byte
    /// alignment). Sampled reads then live-read and detile guest memory
    /// instead of the linear creation shadow. Returns the bound handle;
    /// `None` when no candidate qualifies (already-backed planes are a
    /// silent no-op; an address with no exact-base range, a mapped
    /// candidate that fails a gate, or a failed bind is logged once per
    /// address as unresolved, and a successful bind logs once per
    /// address as bound).
    ///
    /// `pitch`/`plane` are the writeback descriptor's pitch (+12) and
    /// slot index, carried for diagnostics only: the first feed of each
    /// address logs one capped `[bink-feed] entry` line with them plus
    /// the candidate resource's recorded format/dxgi/dims/range size
    /// (all `None`/`0` when no exact-base range exists), so a run log
    /// shows the plane's real shape before any gate rejects it. Format
    /// admission mirrors `present_pixel_conversion`'s byte-width table
    /// for the two shapes sampled detile consumes: typed
    /// `R8Unorm`/`Rgba8Unorm`/`Rgba8UnormSrgb`, plus the
    /// `texture_format: None` raw shapes stamped with DXGI 61 (R8) or
    /// 28/29 (RGBA8) — previously those stamped shapes rejected here
    /// while presentation admitted them.
    ///
    /// Deviation from the literal record-then-bind order: the shadow is
    /// resized to the range size before `bind_proven_guest_backing`,
    /// because that gate derives the proven span from `data.len()` and
    /// then clears `data` itself — clearing first would bind a zero
    /// span. The end state is the specified one (`shadow_len == range
    /// size`, `data` empty, swizzle recorded, backing bound); on bind
    /// failure the prior swizzle/shadow/data are restored.
    pub(crate) fn feed_bink_plane(
        &mut self,
        memory: &GuestMemory,
        address: u64,
        pitch: u32,
        plane: u64,
    ) -> Option<GraphicsHandle> {
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

        let unresolved = |reason: &str| {
            if bink_feed_log_once(&BINK_FEED_UNRESOLVED_LOGGED, address) {
                eprintln!("[bink-feed] unresolved address={address:#x} reason={reason}");
            }
            None
        };

        // Capped entry trace (once per address): the candidate shape as
        // recorded, before any gate below rejects it. A missing range,
        // unmapped range or missing resource reports format=None /
        // dxgi_format=0 / dims=unknown with the range size still shown
        // when a reservation exists, so the first feed line in a run
        // log discriminates "no GPU texture backed this plane" from
        // "backed, but format/dims/size rejected it".
        if bink_feed_log_once(&BINK_FEED_ENTRY_LOGGED, address) {
            let range = self.gpu_addresses.ranges.get(&address);
            let (format, dxgi_format, dims, range_size) = match range {
                Some(range) => {
                    let res = range
                        .mapped
                        .and_then(|(handle, _)| self.resources.get(&handle));
                    match res {
                        Some(res) => (
                            res.texture_format,
                            res.dxgi_format,
                            format!("{}x{}", res.desc.width, res.desc.height),
                            range.size,
                        ),
                        None => (None, 0, "unknown".to_string(), range.size),
                    }
                }
                None => (None, 0, "unknown".to_string(), 0),
            };
            eprintln!(
                "[bink-feed] entry address={address:#x} plane={plane} pitch={pitch} \
                 format={format:?} dxgi_format={dxgi_format} dims={dims} range_size={range_size}"
            );
        }

        // Exact-base GPU range; reservations are keyed by base.
        let Some(range) = self.gpu_addresses.ranges.get(&address).copied() else {
            return unresolved("no exact-base GPU range for plane address");
        };
        let Some((handle, offset)) = range.mapped.filter(|(_, offset)| *offset == 0) else {
            return unresolved("exact-base range is not mapped at offset 0");
        };
        let Some(res) = self.resources.get(&handle) else {
            return unresolved("mapped resource is missing");
        };
        if res.guest_backing_addr.is_some() || self.effective_guest_backing_addr(handle).is_some() {
            // Already guest-backed (bound, or proven whole-resource
            // mapping): nothing to feed, and not an unresolved plane.
            return None;
        }
        // Byte widths mirror `present_pixel_conversion` (presentation.rs)
        // for the shapes sampled detile consumes (R8/RGBA8 SRV formats):
        // typed R8/RGBA8 including the sRGB variant, plus the
        // `texture_format: None` raw shapes whose stamped dxgi_format is
        // 61 (R8) or 28/29 (RGBA8). BGRA-stamped shapes (87/91) stay
        // unresolved: no BGRA `TextureFormat`/SRV format exists in-tree
        // for sampled detile to consume. Note binding a stamped/sRGB
        // shape here does not make it sampleable — sampled reads gate
        // separately on `texture_format` and SRV format downstream.
        let element_bytes = match res.texture_format {
            Some(TextureFormat::R8Unorm) => 1,
            Some(TextureFormat::Rgba8Unorm | TextureFormat::Rgba8UnormSrgb) => 4,
            None if res.dxgi_format == 61 => 1,
            None if matches!(res.dxgi_format, 28 | 29) => 4,
            _ => return unresolved("texture format is not R8/RGBA8"),
        };
        let width = match u32::try_from(res.desc.width) {
            Ok(width) if width > 0 && res.desc.height > 0 => width,
            _ => return unresolved("texture extent is empty or unrepresentable"),
        };
        if res.desc.dimension != ResourceDimension::Texture2D
            || res.desc.mip_levels != 1
            || res.desc.depth_or_array_size != 1
        {
            return unresolved("texture is not single-mip Texture2D");
        }
        if range.device != res.device {
            return unresolved("range device does not own the resource");
        }
        if Self::resource_is_render_produced(res) {
            return unresolved("texture is render-produced");
        }
        let layout = match TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: res.desc.height as usize,
            element: match ElementLayout::from_bytes(element_bytes) {
                Ok(element) => element,
                Err(_) => return unresolved("element layout is unsupported"),
            },
            swizzle: SwizzleMode::Block4KBS,
            pipe_bank_xor: 0,
        }) {
            Ok(layout) => layout,
            Err(_) => return unresolved("Block4KBS tiled layout is unsupported"),
        };
        if range.size != layout.tiled_byte_len() as u64 {
            return unresolved("range size is not the Block4KBS tiled size");
        }
        let Ok(range_usize) = usize::try_from(range.size) else {
            return unresolved("range size is unrepresentable");
        };
        if memory.validate_access(address, range_usize, "read").is_err() {
            return unresolved("plane span is not readable in guest memory");
        }

        // Mutate under rollback: resize the shadow to the proven span so
        // the bind gate adopts it (see the deviation note above), record
        // the swizzle, then bind; the bind clears `data` on success.
        let prior_swizzle = self.swizzle_modes.get(&handle).copied();
        let (prior_shadow_len, mut prior_data) = {
            let res = self.resources.get_mut(&handle).expect("resource checked above");
            (res.shadow_len, std::mem::take(&mut res.data))
        };
        let mut grown = Vec::new();
        if grown.try_reserve_exact(range_usize).is_err() {
            let res = self.resources.get_mut(&handle).expect("resource checked above");
            res.data = prior_data;
            res.shadow_len = prior_shadow_len;
            return unresolved("tiled shadow allocation failed");
        }
        grown.resize(range_usize, 0);
        {
            let res = self.resources.get_mut(&handle).expect("resource checked above");
            res.data = grown;
            res.shadow_len = range.size;
        }
        self.swizzle_modes.insert(handle, SwizzleMode::Block4KBS);
        match self.bind_proven_guest_backing(handle, address, 16) {
            Ok(()) => {
                if bink_feed_log_once(&BINK_FEED_BOUND_LOGGED, address) {
                    eprintln!(
                        "[bink-feed] bound address={address:#x} handle={:#x} bytes={}",
                        handle.to_u64(),
                        range.size
                    );
                }
                Some(handle)
            }
            Err(error) => {
                match prior_swizzle {
                    Some(swizzle) => {
                        self.swizzle_modes.insert(handle, swizzle);
                    }
                    None => {
                        self.swizzle_modes.remove(&handle);
                    }
                }
                let res = self.resources.get_mut(&handle).expect("resource checked above");
                res.data = prior_data;
                res.shadow_len = prior_shadow_len;
                let reason = format!("proven bind refused: {error}");
                unresolved(&reason)
            }
        }
    }

    pub fn create_committed_resource(
        &mut self,
        device: GraphicsHandle,
        desc: ResourceDesc,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        let texture_format = (desc.dimension == ResourceDimension::Texture2D && desc.format_rgba8)
            .then_some(TextureFormat::Rgba8Unorm);
        self.create_committed_resource_with_texture_format(
            device,
            desc,
            texture_format,
            initial_state,
            guest_addr,
        )
    }

    /// Create a committed resource while recording the texel format of a 2D
    /// texture. The guest resource path uses this for textures that are larger
    /// than the bounded software texture cache, so descriptors and UAVs see the
    /// same format metadata as for a mip-aware texture.
    pub(crate) fn create_committed_resource_with_texture_format(
        &mut self,
        device: GraphicsHandle,
        desc: ResourceDesc,
        texture_format: Option<TextureFormat>,
        initial_state: ResourceStates,
        guest_addr: Option<u64>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        if texture_format.is_some() && desc.dimension != ResourceDimension::Texture2D {
            return Err(GraphicsError::Unsupported(
                "texel format on a non-texture resource",
            ));
        }
        let handle = self.allocate_handle();
        let size = match (desc.dimension, texture_format) {
            (ResourceDimension::Buffer, _) => usize::try_from(desc.width)
                .map_err(|_| GraphicsError::Unsupported("buffer size"))?,
            (ResourceDimension::Texture2D, Some(format)) => {
                let width = u32::try_from(desc.width)
                    .map_err(|_| GraphicsError::Unsupported("texture width"))?;
                format.level_offset(width, desc.height, u32::from(desc.mip_levels.max(1)))
            }
            (ResourceDimension::Texture2D, None) => usize::try_from(desc.width)
                .ok()
                .and_then(|width| width.checked_mul(desc.height as usize))
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or(GraphicsError::Unsupported("texture size"))?,
            _ => usize::try_from(desc.width)
                .map_err(|_| GraphicsError::Unsupported("resource size"))?,
        };
        if let Some(base) = guest_addr {
            let stop = base
                .checked_add(size as u64)
                .ok_or(GraphicsError::InvalidGpuAddress)?;
            if self.phoenix_v16_msaa.values().any(|r| {
                r.device == device && base < r.desc.base + r.desc.bytes && r.desc.base < stop
            }) {
                return Err(GraphicsError::Unsupported(
                    "ordinary resource overlaps native MSAA",
                ));
            }
        }
        let dxgi_format = texture_format
            .map(|format| match format {
                TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
                TextureFormat::R8Unorm => 61,
                TextureFormat::R8Uint => 62,
                TextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
                TextureFormat::Bc1Unorm => DXGI_FORMAT_BC1_UNORM,
                TextureFormat::Bc3Unorm => DXGI_FORMAT_BC3_UNORM,
                TextureFormat::Bc7Unorm => DXGI_FORMAT_BC7_UNORM,
                TextureFormat::Rgba16Float => 10,
                TextureFormat::Rg16Float => 34,
                TextureFormat::Rg16Unorm => 35,
                TextureFormat::Rg32Float => 16,
                TextureFormat::R32Float => 41,
                TextureFormat::Rgba32Float => 2,
                TextureFormat::Rgba32Uint => 3,
                TextureFormat::Rgba32Sint => 4,
                TextureFormat::Rgba16Unorm => 11,
                TextureFormat::Rgba16Uint => 12,
                TextureFormat::Rgba16Snorm => 13,
                TextureFormat::Rgba16Sint => 14,
                TextureFormat::Rg32Uint => 17,
                TextureFormat::Rg32Sint => 18,
                TextureFormat::Rgb10A2Unorm => 24,
                TextureFormat::Rgb10A2Uint => 25,
                TextureFormat::Rgba8UnormSrgb => 29,
                TextureFormat::Rgba8Uint => 30,
                TextureFormat::Rgba8Snorm => 31,
                TextureFormat::Rgba8Sint => 32,
                TextureFormat::Rg16Uint => 36,
                TextureFormat::Rg16Snorm => 37,
                TextureFormat::Rg16Sint => 38,
                TextureFormat::R32Sint => 43,
                TextureFormat::Rg8Unorm => 49,
                TextureFormat::Rg8Uint => 50,
                TextureFormat::Rg8Snorm => 51,
                TextureFormat::Rg8Sint => 52,
                TextureFormat::R16Float => 54,
                TextureFormat::R16Unorm => 56,
                TextureFormat::R16Uint => 57,
                TextureFormat::R16Snorm => 58,
                TextureFormat::R16Sint => 59,
                TextureFormat::R8Snorm => 63,
                TextureFormat::R8Sint => 64,
                TextureFormat::R11G11B10Float => 26,
                TextureFormat::R32FloatX8X24Typeless => 21,
                TextureFormat::X32TypelessG8X24Uint => 22,
            })
            .unwrap_or(0);
        // CXXVIII: fail cleanly when the software shadow cannot be allocated.
        let mut shadow = Vec::new();
        shadow
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::Unsupported("resource shadow allocation failed"))?;
        shadow.resize(size, 0u8);
        self.resources.insert(
            handle,
            GraphicsResource {
                handle,
                device,
                desc,
                state: initial_state,
                guest_backing_addr: guest_addr,
                guest_borrowed: false,
                data: shadow,
                shadow_len: size as u64,
                texture_format,
                rendered_epoch: 0,
                guest_write_epoch: 0,
                phoenix_v36_4_clear_epoch: 0,
                presented_epoch: 0,
                presented_guest_epoch: 0,
                draw_count_since_present: 0,
                explicit_clear_since_present: false,
                last_submitted_ns: 0,
                last_gpu_completed_ns: 0,
                dxgi_format,
            },
        );
        self.bump_range_table_version();
        Ok(handle)
    }

    /// Reserve a guest GPU virtual address range on a device.
    ///
    /// The range must be nonzero, 4-byte aligned and non-overlapping with
    /// every live reservation in this context. Reserving address space does
    /// not create or map a resource. This model is explicitly neutral: it
    /// does not claim the Xbox GPU page-table layout or any console mapping
    /// granularity.
    pub fn reserve_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        self.gpu_addresses.reserve(device, base, size)
    }

    /// Map a committed resource range into an existing reservation.
    ///
    /// `base` and `size` must exactly match the reservation, `offset` must be
    /// 4-byte aligned, and the mapped range must lie inside the resource.
    pub fn map_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
        size: u64,
        resource: GraphicsHandle,
        offset: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let length = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if length.device != device {
            return Err(GraphicsError::Unsupported(
                "mapped resource belongs to another device",
            ));
        }
        let resource_len = length.shadow_len;
        let mapped = self
            .gpu_addresses
            .map(device, base, size, resource, offset, resource_len);
        if mapped.is_ok() {
            // A new whole-resource mapping can make
            // `proven_mapped_guest_backing` resolve where it did not
            // (or stop resolving, on a duplicate mapping): the cached
            // range table must rebuild before the next slice counts
            // stores against it.
            self.bump_range_table_version();
        }
        mapped
    }

    /// Remove the resource mapping from a reservation without releasing it.
    pub fn unmap_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        let unmapped = self.gpu_addresses.unmap(device, base);
        if unmapped.is_ok() {
            self.bump_range_table_version();
        }
        unmapped
    }

    /// Release an unmapped reservation.
    pub fn release_gpu_address(
        &mut self,
        device: GraphicsHandle,
        base: u64,
    ) -> Result<(), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        self.gpu_addresses.release(device, base)
    }

    /// Translate a guest GPU virtual address back to its resource and byte
    /// offset. The whole requested range must lie inside one mapped
    /// reservation.
    pub fn translate_gpu_address(
        &self,
        device: GraphicsHandle,
        address: u64,
        len: u64,
    ) -> Result<(GraphicsHandle, usize), GraphicsError> {
        if !self.devices.contains_key(&device) {
            return Err(GraphicsError::InvalidDeviceHandle);
        }
        match self.gpu_addresses.translate(device, address, len) {
            Ok((resource, offset)) => {
                if !self.resources.contains_key(&resource) {
                    return Err(GraphicsError::InvalidResourceHandle);
                }
                Ok((resource, offset))
            }
            Err(GraphicsError::GpuAddressNotMapped) => {
                let end = address
                    .checked_add(len)
                    .ok_or(GraphicsError::InvalidGpuAddress)?;
                for res in self.resources.values() {
                    if res.device == device
                        && let Some(base) = res.guest_backing_addr
                        && let Some(limit) = base.checked_add(res.shadow_len)
                        && base <= address
                        && end <= limit
                    {
                        let offset = usize::try_from(address - base)
                            .map_err(|_| GraphicsError::InvalidGpuAddress)?;
                        return Ok((res.handle, offset));
                    }
                }
                Err(GraphicsError::GpuAddressNotMapped)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod bink_feed_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

    const BASE: u64 = 0x10_0000;

    /// Committed single-mip R8 texture (linear shadow) with only a
    /// tiled-size GPU range mapped at its base: the range is inserted
    /// directly because `map_gpu_address` refuses a mapping larger than
    /// the linear shadow — that size mismatch is exactly why the plane
    /// has no proven backing before the feed.
    fn r8_with_tiled_range() -> (GraphicsContext, GraphicsHandle, TiledSurfaceLayout) {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let h = g
            .create_committed_resource_with_texture_format(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 8,
                    height: 8,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                Some(TextureFormat::R8Unorm),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: 8,
            height: 8,
            element: ElementLayout::from_bytes(1).unwrap(),
            swizzle: SwizzleMode::Block4KBS,
            pipe_bank_xor: 0,
        })
        .unwrap();
        g.reserve_gpu_address(device, BASE, layout.tiled_byte_len() as u64)
            .unwrap();
        g.gpu_addresses
            .ranges
            .get_mut(&BASE)
            .unwrap()
            .mapped = Some((h, 0));
        assert_eq!(g.effective_guest_backing_addr(h), None);
        (g, h, layout)
    }

    #[test]
    fn feed_binds_tiled_range_and_sampled_reads_detile_guest_writes() {
        let (mut g, h, layout) = r8_with_tiled_range();
        let mut m = GuestMemory::new();
        m.map_region(BASE, 0x1_0000, MemoryPermissions::READ_WRITE)
            .unwrap();

        // Guest writes the tiled plane before any feed.
        let linear1: Vec<u8> = (0..64u32).map(|i| (i * 3 + 1) as u8).collect();
        m.write_bytes(BASE, &layout.tile_from_linear(&linear1).unwrap())
            .unwrap();

        assert_eq!(g.feed_bink_plane(&m, BASE, 8, 0), Some(h));
        assert_eq!(g.swizzle_modes[&h], SwizzleMode::Block4KBS);
        assert_eq!(
            g.resources[&h].shadow_len,
            layout.tiled_byte_len() as u64
        );
        assert!(g.resources[&h].data.is_empty());
        assert_eq!(g.effective_guest_backing_addr(h), Some(BASE));

        let hash1 = GraphicsContext::sampled_texture_content_hash(&linear1);
        let read1 = g
            .read_sampled_texture_level_hashed(h, &m, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!(read1.0 .3, linear1);
        assert_eq!(read1.1, hash1);

        // Second guest write changes the sampled bytes and hash; the
        // already-bound plane is fed again as a no-op.
        let linear2: Vec<u8> = (0..64u32).map(|i| 200u8.wrapping_sub(i as u8)).collect();
        m.write_bytes(BASE, &layout.tile_from_linear(&linear2).unwrap())
            .unwrap();
        assert_eq!(g.feed_bink_plane(&m, BASE, 8, 0), None);
        let read2 = g
            .read_sampled_texture_level_hashed(h, &m, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!(read2.0 .3, linear2);
        assert_ne!(read2.1, hash1);
    }

    #[test]
    fn feed_unmapped_address_is_noop() {
        let (mut g, h, _layout) = r8_with_tiled_range();
        let m = GuestMemory::new();
        assert_eq!(g.feed_bink_plane(&m, 0xDEAD_0000, 0, 0), None);
        assert_eq!(g.effective_guest_backing_addr(h), None);
        assert!(!g.swizzle_modes.contains_key(&h));
    }

    /// The `texture_format: None` raw shape stamped DXGI 61 (R8) —
    /// admitted by `present_pixel_conversion` — must feed like the typed
    /// `Some(R8Unorm)` shape: the tiled-size range binds and sampled
    /// reads detile. Also pins the sRGB typed shape (element bytes 4).
    #[test]
    fn feed_binds_dxgi_stamped_r8_and_srgb_rgba8() {
        // (None, 61) R8.
        let (mut g, h, layout) = r8_with_tiled_range();
        {
            let res = g.resources.get_mut(&h).unwrap();
            res.texture_format = None;
            res.dxgi_format = 61;
        }
        let mut m = GuestMemory::new();
        m.map_region(BASE, 0x1_0000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let linear: Vec<u8> = (0..64u32).map(|i| (i * 5 + 2) as u8).collect();
        m.write_bytes(BASE, &layout.tile_from_linear(&linear).unwrap())
            .unwrap();
        assert_eq!(g.feed_bink_plane(&m, BASE, 8, 0), Some(h));
        assert_eq!(g.effective_guest_backing_addr(h), Some(BASE));
        // Consumer limit (pinned, not a feed failure): sampled reads
        // also require `texture_format == Some(SRV format)`
        // (`textured_execute.rs` sampled-level gate), so a stamped
        // `None` shape binds here but is not yet sampleable; the typed
        // shape in `feed_binds_tiled_range_...` above is the sampled path.
        assert_eq!(
            g.read_sampled_texture_level_hashed(h, &m, TextureFormat::R8Unorm, 0),
            Err(GraphicsError::InvalidDescriptor)
        );
        let _ = &linear;

        // Some(Rgba8UnormSrgb) 4-byte element: bind succeeds on the
        // tiled-size range (sampled detile gates on the SRV format,
        // which is the caller's Rgba8Unorm here, not the stamped one).
        let (mut g, h, layout) = r8_with_tiled_range();
        {
            let res = g.resources.get_mut(&h).unwrap();
            res.texture_format = Some(TextureFormat::Rgba8UnormSrgb);
            res.dxgi_format = 29;
        }
        // Rebuild the range at the RGBA8 tiled size for the 8x8 extent.
        let rgba_layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: 8,
            height: 8,
            element: ElementLayout::from_bytes(4).unwrap(),
            swizzle: SwizzleMode::Block4KBS,
            pipe_bank_xor: 0,
        })
        .unwrap();
        g.gpu_addresses
            .ranges
            .get_mut(&BASE)
            .unwrap()
            .size = rgba_layout.tiled_byte_len() as u64;
        assert_eq!(g.feed_bink_plane(&m, BASE, 32, 0), Some(h));
        assert_eq!(g.effective_guest_backing_addr(h), Some(BASE));
        let _ = layout;
    }
}
