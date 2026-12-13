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
