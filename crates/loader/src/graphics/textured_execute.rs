/// `XENORA_PHOENIX_V36_8_SAMPLERS=1`, latched: it was read per table
/// resolution (per shader input per draw).
fn console_samplers_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("XENORA_PHOENIX_V36_8_SAMPLERS").is_some_and(|v| v == "1"))
}

impl GraphicsContext {
    /// Explicit host-selected standard GFX10 tiled RGBA8 backing.
    /// Only one mip and one slice. No Scarlett enum or resource flag is inferred.
    pub fn create_committed_standard_texture2d(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        swizzle: xenora_texture::SwizzleMode,
        tiled_bytes: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_committed_standard_texture2d_format(
            device,
            width,
            height,
            TextureFormat::Rgba8Unorm,
            swizzle,
            tiled_bytes,
        )
    }

    pub(crate) fn create_committed_standard_texture2d_format(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        format: TextureFormat,
        swizzle: xenora_texture::SwizzleMode,
        tiled_bytes: &[u8],
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_standard_texture_backing(
            device,
            width,
            height,
            format,
            swizzle,
            tiled_bytes.len(),
            Some(tiled_bytes),
        )
    }

    // Guest-backed views need a correctly sized shadow for the alias proof,
    // but no caller-owned pixels to copy into it.
    fn create_standard_texture_backing(
        &mut self,
        device: GraphicsHandle,
        width: u32,
        height: u32,
        format: TextureFormat,
        swizzle: xenora_texture::SwizzleMode,
        size: usize,
        pixels: Option<&[u8]>,
    ) -> Result<GraphicsHandle, GraphicsError> {
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
        let elem = match format {
            TextureFormat::R8Unorm | TextureFormat::A8Unorm => 1,
            TextureFormat::Rgba8Unorm => 4,
            _ => return Err(GraphicsError::Unsupported("standard texture format")),
        };
        if !matches!(
            swizzle,
            SwizzleMode::Linear
                | SwizzleMode::Micro256BS
                | SwizzleMode::Block4KBS
                | SwizzleMode::Block64KBS
        ) {
            return Err(GraphicsError::Unsupported(
                "standard texture layout or extent",
            ));
        }
        // A linear surface has no tile grid, so the 256-texel standard-tile
        // bound does not describe it: the guest's own splash surface is a
        // 1920-wide linear texture. Linear surfaces keep a separate, explicit
        // extent bound and no tiling assumption.
        let max_dimension = if swizzle == SwizzleMode::Linear {
            MAX_LINEAR_TEXTURE_DIMENSION
        } else {
            MAX_STANDARD_TILED_DIMENSION
        };
        if !(1..=max_dimension).contains(&width) || !(1..=max_dimension).contains(&height) {
            return Err(GraphicsError::Unsupported(
                "standard texture layout or extent",
            ));
        }
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: height as usize,
            element: ElementLayout::from_bytes(elem)
                .map_err(|_| GraphicsError::InvalidDescriptor)?,
            swizzle,
            pipe_bank_xor: 0,
        })
        .map_err(|_| GraphicsError::Unsupported("standard texture layout"))?;
        if size != layout.tiled_byte_len() || pixels.is_some_and(|bytes| bytes.len() != size) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut backing = Vec::new();
        backing
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::Unsupported("standard texture backing allocation"))?;
        if let Some(bytes) = pixels {
            backing.extend_from_slice(bytes);
        } else {
            backing.resize(size, 0);
        }
        let resource = self.create_committed_resource_with_texture_format(
            device,
            ResourceDesc {
                dimension: ResourceDimension::Texture2D,
                width: u64::from(width),
                height,
                depth_or_array_size: 1,
                mip_levels: 1,
                format_rgba8: format == TextureFormat::Rgba8Unorm,
            },
            Some(format),
            ResourceStates::COMMON,
            None,
        )?;
        let created = self
            .resources
            .get_mut(&resource)
            .expect("newly created resource");
        created.shadow_len = backing.len() as u64;
        created.data = backing;
        self.swizzle_modes.insert(resource, swizzle);
        Ok(resource)
    }

    /// Experimental borrowed-memory standard texture.
    /// Host backing model only; not a verified Xbox VIDMM contract.
    fn reap_address_r8_resources(&mut self) {
        let candidates = self.address_r8_resources.clone();

        for handle in candidates {
            if self.resource_reference_count(handle) == 0 {
                let _ = self.destroy_resource(handle);
            }
        }
    }

    // PHOENIX_GRAPHICS_BATCH_V6: same lifetime and backing checks for both sampled formats.
    pub(crate) fn create_address_texture_srv(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
        format: TextureFormat,
        linear_surface: bool,
        dest: CpuDescriptorHandle,
    ) -> Result<(), GraphicsError> {
        if !matches!(
            format,
            TextureFormat::R8Unorm | TextureFormat::A8Unorm | TextureFormat::Rgba8Unorm
        ) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        self.reap_address_r8_resources();

        // PHOENIX_V80_SRV_PLACED_REUSE: an address-less SRV can name a guest
        // span that is already a live placed resource (the guest placed the
        // splash texture with CreatePlacedResourceX, uploaded into it, then
        // handed us its VA in the view base word). Building a borrowed
        // shadow over that same span would alias it, and the alias proof
        // correctly refuses — so reuse the placed resource itself: same
        // device, same guest VA, same Texture2D extent and format is the same
        // texture, and it already holds the uploaded pixels. Nothing is
        // recorded in `address_r8_resources` because this handle is owned by
        // the placement registry, not by the borrowed-texture reaper.
        let placed = self
            .resources
            .values()
            .find(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(base)
                    && r.desc.dimension == ResourceDimension::Texture2D
                    && r.desc.width == u64::from(width)
                    && r.desc.height == height
                    && r.texture_format == Some(format)
            })
            .map(|r| r.handle);
        if let Some(handle) = placed {
            let result = self.write_descriptor(
                dest,
                DescriptorHeapType::CbvSrvUav,
                Descriptor::Srv {
                    resource: handle,
                    format,
                    level: 0,
                },
                Some(device),
            );
            if result.is_ok() {
                eprintln!(
                    "[PHOENIX-V80-SRV-PLACED-REUSE] base={base:#x} {width}x{height} fmt={format:?} handle={handle:?}"
                );
            }
            return result;
        }

        let existing = self.address_r8_resources.iter().copied().find(|h| {
            self.resources.get(h).is_some_and(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(base)
                    && r.desc.width == u64::from(width)
                    && r.desc.height == height
                    && r.texture_format == Some(format)
            })
        });

        let (handle, created) = match existing {
            Some(h) => (h, false),
            None => {
                if self.address_r8_resources.len() >= 256 {
                    return Err(GraphicsError::Unsupported(
                        "address-backed texture capacity",
                    ));
                }

                let h = if linear_surface {
                    self.create_borrowed_linear_texture(
                        device, memory, base, width, height, format,
                    )?
                } else {
                    self.create_borrowed_standard_texture(
                        device, memory, base, width, height, format,
                    )?
                };

                self.address_r8_resources.push(h);
                (h, true)
            }
        };

        let result = self.write_descriptor(
            dest,
            DescriptorHeapType::CbvSrvUav,
            Descriptor::Srv {
                resource: handle,
                format,
                level: 0,
            },
            Some(device),
        );

        if result.is_err() && created {
            self.destroy_resource(handle)?;
        }

        result
    }

    pub fn create_borrowed_standard_r8(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
    ) -> Result<GraphicsHandle, GraphicsError> {
        self.create_borrowed_standard_texture(
            device,
            memory,
            base,
            width,
            height,
            TextureFormat::R8Unorm,
        )
    }

    pub(crate) fn create_borrowed_standard_texture(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
        format: TextureFormat,
    ) -> Result<GraphicsHandle, GraphicsError> {
        let element_bytes = match format {
            TextureFormat::R8Unorm | TextureFormat::A8Unorm => 1,
            TextureFormat::Rgba8Unorm => 4,
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

        if base == 0
            || base % 4096 != 0
            || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&width)
            || !(1..=MAX_STANDARD_TILED_DIMENSION).contains(&height)
        {
            eprintln!(
                "[borrowed-texture] reject reason=base-or-extent base={base:#x} aligned={} {width}x{height} max={MAX_STANDARD_TILED_DIMENSION}",
                base % 4096 == 0
            );
            return Err(GraphicsError::InvalidDescriptor);
        }

        let swizzle = SwizzleMode::Block4KBS;
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: height as usize,
            element: ElementLayout::from_bytes(element_bytes)
                .map_err(|_| GraphicsError::InvalidDescriptor)?,
            swizzle,
            pipe_bank_xor: 0,
        })
        .map_err(|_| GraphicsError::InvalidDescriptor)?;

        let size = layout.tiled_byte_len();
        let end = base
            .checked_add(size as u64)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        memory.validate_access(base, size, "read").map_err(|e| {
            eprintln!("[borrowed-texture] reject reason=span base={base:#x} size={size} err={e:?}");
            GraphicsError::from(e)
        })?;

        for resource in self.resources.values() {
            if let Some(other) = resource.guest_backing_addr {
                let limit = other
                    .checked_add((resource.data.len() as u64).max(resource.shadow_len))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if base < limit && other < end {
                    eprintln!(
                        "[borrowed-texture] reject reason=overlap base={base:#x} end={end:#x} other={other:#x} other_end={limit:#x} other_desc={:?}x{} dim={:?}",
                        resource.desc.width, resource.desc.height, resource.desc.dimension
                    );
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
        }

        let handle = self
            .create_standard_texture_backing(device, width, height, format, swizzle, size, None)?;

        // The validated borrowed span above (4096-aligned base, readable
        // guest range, no overlap with live guest backing) is the proof;
        // route the binding through the shared proof gate so aliasing a
        // placed span or binding a render-produced resource fails closed.
        // The fresh texture cannot be render-produced, so only an alias
        // against a placed span can reject here; destroy on rejection so no
        // unbound shadow is left behind.
        if let Err(error) = self.bind_proven_guest_backing(handle, base, 4096) {
            let _ = self.destroy_resource(handle);
            return Err(error);
        }

        Ok(handle)
    }

    /// Borrowed *linear* guest texture: the guest's own splash surface is an
    /// 8,294,400-byte row-major RGBA8 image (`layout=0x100`, row pitch 7680 =
    /// 1920 x 4), which the standard tiled path cannot represent at all —
    /// that path is `Block4KBS` with a 256-texel extent bound. A linear
    /// surface has no tile grid, so its host layout is the identity mapping
    /// of the guest bytes, and sampled reads detile through the same
    /// `TiledSurfaceLayout` with `SwizzleMode::Linear` (tile 1x1, so the
    /// "detile" is a copy).
    ///
    /// Admission is deliberately narrow, and every condition is a measured
    /// property of the surface rather than a layout guess:
    /// * `base` is nonzero and aligned to the 256-byte surface alignment the
    ///   texture computer reports;
    /// * `width`/`height` are inside the linear D3D12 extent bound;
    /// * the tight row pitch (`width * element`) is already a multiple of
    ///   256, so the guest's aligned pitch and the tight pitch agree and
    ///   row-major reads cannot drift. A surface whose pitch needs rounding
    ///   is refused rather than read with the wrong stride;
    /// * the span is readable and does not alias another live resource or a
    ///   placed entry (the shared `bind_proven_guest_backing` proof).
    pub(crate) fn create_borrowed_linear_texture(
        &mut self,
        device: GraphicsHandle,
        memory: &GuestMemory,
        base: u64,
        width: u32,
        height: u32,
        format: TextureFormat,
    ) -> Result<GraphicsHandle, GraphicsError> {
        let element_bytes: usize = match format {
            TextureFormat::R8Unorm | TextureFormat::A8Unorm => 1,
            TextureFormat::Rgba8Unorm => 4,
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};

        let row_bytes = u64::from(width)
            .checked_mul(element_bytes as u64)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if base == 0
            || base % 256 != 0
            || !(1..=MAX_LINEAR_TEXTURE_DIMENSION).contains(&width)
            || !(1..=MAX_LINEAR_TEXTURE_DIMENSION).contains(&height)
            || row_bytes == 0
            || row_bytes % 256 != 0
        {
            eprintln!(
                "[borrowed-linear] reject reason=shape base={base:#x} aligned={} {width}x{height} row={row_bytes}",
                base % 256 == 0
            );
            return Err(GraphicsError::InvalidDescriptor);
        }

        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: width as usize,
            height: height as usize,
            element: ElementLayout::from_bytes(element_bytes)
                .map_err(|_| GraphicsError::InvalidDescriptor)?,
            swizzle: SwizzleMode::Linear,
            pipe_bank_xor: 0,
        })
        .map_err(|_| GraphicsError::InvalidDescriptor)?;
        let size = layout.tiled_byte_len();
        let end = base
            .checked_add(size as u64)
            .ok_or(GraphicsError::InvalidDescriptor)?;

        memory.validate_access(base, size, "read").map_err(|e| {
            eprintln!("[borrowed-linear] reject reason=span base={base:#x} size={size} err={e:?}");
            GraphicsError::from(e)
        })?;

        for resource in self.resources.values() {
            if let Some(other) = resource.guest_backing_addr {
                let limit = other
                    .checked_add((resource.data.len() as u64).max(resource.shadow_len))
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if base < limit && other < end {
                    eprintln!(
                        "[borrowed-linear] reject reason=overlap base={base:#x} end={end:#x} other={other:#x} other_end={limit:#x}"
                    );
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
        }

        let handle = self.create_standard_texture_backing(
            device,
            width,
            height,
            format,
            SwizzleMode::Linear,
            size,
            None,
        )?;
        if let Err(error) = self.bind_proven_guest_backing(handle, base, 256) {
            let _ = self.destroy_resource(handle);
            return Err(error);
        }
        eprintln!(
            "[borrowed-linear] bound base={base:#x} {width}x{height} row={row_bytes} size={size} fmt={format:?} handle={handle:?}"
        );
        Ok(handle)
    }

    /// Reserve `size` bytes without zero-filling them, let `fill` write
    /// into the spare capacity, and only then publish the length.
    ///
    /// This replaces the previous `try_reserve_exact` + `resize(size, 0)`
    /// staging pattern (the same shape as the uninitialized readback in
    /// `crates/metal/src/render_parts/prepared_impl.rs`): the zero-fill was
    /// pure waste wherever the subsequent read overwrites every byte, which
    /// is true for all three reads in `read_sampled_texture_level_inner`
    /// (`read_bytes` writes the whole buffer, `read_resource_with_backing`
    /// copies/reads exactly `size` bytes, and `detile_into` partitions the
    /// whole linear buffer). Buffers whose zeros are the actual contents
    /// (the borrowed-texture shadow in `create_borrowed_standard_texture`)
    /// must NOT use this helper.
    fn fill_uninit_buffer(
        size: usize,
        allocation_error: GraphicsError,
        fill: impl FnOnce(&mut [u8]) -> Result<(), GraphicsError>,
    ) -> Result<Vec<u8>, GraphicsError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| allocation_error)?;
        // SAFETY: `try_reserve_exact(size)` guarantees at least `size`
        // writable spare slots. The slice is exclusively owned by the
        // still-length-0 `bytes`, which is not read, moved, or dropped
        // while `fill` runs. If `fill` fails, the vector is dropped at
        // length 0, so no uninitialized byte is ever observed; if it
        // succeeds, the caller contract above guarantees every byte was
        // overwritten before `set_len` publishes them.
        let spare = bytes.spare_capacity_mut();
        debug_assert!(spare.len() >= size);
        let buf = unsafe { std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), size) };
        fill(buf)?;
        // SAFETY: `fill` returned `Ok`, so all `size` bytes are initialized.
        unsafe { bytes.set_len(size) };
        Ok(bytes)
    }

    fn detile_resource(
        texture: &GraphicsResource,
        memory: &GuestMemory,
        backing: Option<u64>,
        tiled_len: usize,
        detile: impl FnOnce(&[u8]) -> Result<Vec<u8>, GraphicsError>,
    ) -> Result<Vec<u8>, GraphicsError> {
        // Only the host shadow can be borrowed directly. A mapped or bound
        // guest range may change without advancing the write epoch.
        if backing.is_none() {
            return detile(
                texture
                    .data
                    .get(..tiled_len)
                    .ok_or(GraphicsError::IndexOutOfRange)?,
            );
        }
        Self::read_and_detile_tiled_scratch(
            tiled_len,
            |buf| Self::read_resource_with_backing(texture, memory, 0, buf, backing),
            detile,
        )
    }

    /// Read a whole tiled level into a retained thread-local scratch
    /// buffer and detile it into a fresh linear buffer, returning the
    /// linear bytes. The tiled buffer is pure intermediate scratch (the
    /// caller keeps only the linear output), so retaining and reusing
    /// its allocation across reads avoids one multi-megabyte allocation
    /// per sampled read of a tiled (e.g. 1080p Bink-plane) texture.
    /// Retention is capped; a scratch larger than the cap is dropped.
    /// Reentrancy is safe: the scratch is taken out of the thread-local
    /// for the duration of the read/detile, so a nested read on the same
    /// thread allocates its own.
    fn read_and_detile_tiled_scratch(
        tiled_len: usize,
        read: impl FnOnce(&mut [u8]) -> Result<(), GraphicsError>,
        detile: impl FnOnce(&[u8]) -> Result<Vec<u8>, GraphicsError>,
    ) -> Result<Vec<u8>, GraphicsError> {
        /// Largest scratch capacity retained between reads.
        const MAX_RETAINED_TILED_SCRATCH: usize = 32 * 1024 * 1024;
        thread_local! {
            static TILED_SCRATCH: std::cell::RefCell<Vec<u8>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut scratch = TILED_SCRATCH.with_borrow_mut(std::mem::take);
        scratch.clear();
        let result = (|| {
            scratch
                .try_reserve_exact(tiled_len)
                .map_err(|_| GraphicsError::Unsupported("tiled sample allocation"))?;
            // SAFETY: `try_reserve_exact` guarantees at least `tiled_len`
            // writable spare slots after the cleared length-0 vector; the
            // buffer is exclusively owned here and not read until `read`
            // has filled every byte and the length is published, matching
            // the `fill_uninit_buffer` contract above.
            let spare = scratch.spare_capacity_mut();
            debug_assert!(spare.len() >= tiled_len);
            let buf = unsafe {
                std::slice::from_raw_parts_mut(spare.as_mut_ptr().cast::<u8>(), tiled_len)
            };
            read(buf)?;
            // SAFETY: `read` returned `Ok`, so all `tiled_len` bytes are
            // initialized (the one-fill contract of the caller).
            unsafe { scratch.set_len(tiled_len) };
            detile(&scratch)
        })();
        // Return the scratch for reuse unless a nested read already
        // retained one or this allocation exceeds the retention cap.
        TILED_SCRATCH.with_borrow_mut(|slot| {
            if slot.is_empty()
                && slot.capacity() == 0
                && scratch.capacity() <= MAX_RETAINED_TILED_SCRATCH
            {
                *slot = scratch;
            }
        });
        result
    }

    /// Log a GPU-detile fallback, sampled to the first eight failures
    /// process-wide so a permanently GPU-less host does not spam per read.
    fn note_bc_detile_fallback(detail: &str) {
        static BC_DETILE_FALLBACKS: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let count = BC_DETILE_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count < 8 {
            eprintln!(
                "[BC-DETILE] GPU detile path failed ({detail}); falling back to CPU detile (fallback #{})",
                count + 1
            );
        }
    }

    /// Try the GPU detile path for one tiled BC1 level: detile on the GPU
    /// via `NativeCompute::detile_tiled_bc` and return the linear compressed
    /// bytes straight from the shared staging buffer. This deliberately
    /// avoids `upload_tiled_bc` + `read_linear_bytes`: that route detiles
    /// into the same buffer, blits every subresource into a BC texture and
    /// copies it all back, while `detile_tiled_bc` hands back exactly the
    /// buffer the blit would have read from. Returns `None` on ANY failure
    /// (no Metal device, detile error); the caller then falls back to CPU
    /// detiling, so this path is purely an optimization and never changes
    /// the returned bytes' meaning.
    ///
    /// The `NativeCompute` context is created once per thread and reused
    /// (its pipeline cache and the metal crate's pooled detile ring make
    /// repeat detiles cheap); a creation failure is remembered for the
    /// thread so GPU-less hosts do not retry device creation per read.
    /// The per-thread `NativeCompute` context shared by the BC detile paths,
    /// created once and remembered even when creation fails.
    fn bc_detile_context() -> Option<std::sync::Arc<xenora_metal::NativeCompute>> {
        thread_local! {
            static BC_DETILE_CONTEXT: std::cell::RefCell<
                Option<Option<std::sync::Arc<xenora_metal::NativeCompute>>>,
            > = const { std::cell::RefCell::new(None) };
        }
        BC_DETILE_CONTEXT.with_borrow_mut(|slot| {
            if slot.is_none() {
                *slot = Some(match xenora_metal::NativeCompute::new() {
                    Ok(context) => Some(std::sync::Arc::new(context)),
                    Err(error) => {
                        Self::note_bc_detile_fallback(&format!(
                            "native Metal unavailable: {error}"
                        ));
                        None
                    }
                });
            }
            match slot.as_ref() {
                Some(Some(context)) => Some(std::sync::Arc::clone(context)),
                _ => None,
            }
        })
    }

    fn try_gpu_detile_bc1(
        layout: &xenora_texture::TiledBcTextureLayout,
        tiled: &[u8],
    ) -> Option<Vec<u8>> {
        let context = Self::bc_detile_context()?;
        let upload = xenora_texture::TiledBcUpload::new(layout, tiled).ok()?;
        match context.detile_tiled_bc(&upload) {
            Ok((bytes, _report)) => Some(bytes),
            Err(error) => {
                Self::note_bc_detile_fallback(&format!("GPU detile failed: {error}"));
                None
            }
        }
    }

    /// GPU-detile a tiled BC level straight out of the guest's dense region:
    /// the region is wrapped once as a shared `MTLBuffer` (cached on the
    /// region, reused by later reads) and the detile reads those host bytes
    /// in place, with no guest-to-scratch copy. `None` on any failure, so the
    /// caller falls back to the copying scratch path.
    fn try_dense_uma_detile_bc1(
        layout: &xenora_texture::TiledBcTextureLayout,
        memory: &GuestMemory,
        backing: u64,
    ) -> Option<Vec<u8>> {
        let context = Self::bc_detile_context()?;
        let tiled_len = layout.byte_len();
        let wrapped =
            memory.with_dense_uma(backing, tiled_len as u64, &context, |buffer, offset| {
                let end = offset.checked_add(tiled_len)?;
                let tiled = buffer.as_bytes().get(offset..end)?;
                let upload = xenora_texture::TiledBcUpload::new(layout, tiled).ok()?;
                match context.detile_tiled_bc(&upload) {
                    Ok((bytes, _report)) => Some(bytes),
                    Err(error) => {
                        Self::note_bc_detile_fallback(&format!(
                            "GPU detile from dense guest UMA failed: {error}"
                        ));
                        None
                    }
                }
            });
        match wrapped {
            Ok(bytes) => bytes.flatten(),
            Err(error) => {
                Self::note_bc_detile_fallback(&format!("dense guest UMA wrap failed: {error}"));
                None
            }
        }
    }

    /// Read a single-level, single-layer tiled BC1/BC3/BC7 texture (the
    /// layout recorded in `swizzle_modes`) as tightly packed linear blocks
    /// of `texture_format`. The tiled bytes are read live (guest backing
    /// when present, else the host shadow) and detiled — via GPU
    /// upload path when it succeeds, otherwise via CPU
    /// `linearize_cpu_into` — into the same linear layout the
    /// uncompressed tiled branch returns for `Rgba8`. Detiling copies
    /// whole blocks, so it is format-agnostic beyond the block size the
    /// layout carries.
    fn read_tiled_bc_sampled(
        &self,
        texture: &GraphicsResource,
        memory: &GuestMemory,
        backing: Option<u64>,
        swizzle: xenora_texture::SwizzleMode,
        texture_format: TextureFormat,
        width: u32,
        height: u32,
        compute_hash: bool,
    ) -> Result<((TextureFormat, u32, u32, Vec<u8>), Option<(u64, u64)>), GraphicsError> {
        let bc_format = match texture_format {
            TextureFormat::Bc1Unorm => xenora_texture::BcFormat::Bc1,
            TextureFormat::Bc3Unorm => {
                xenora_texture::BcFormat::BcAlpha(xenora_texture::BcAlphaFormat::Bc3)
            }
            TextureFormat::Bc7Unorm => xenora_texture::BcFormat::Bc7,
            _ => return Err(GraphicsError::Unsupported("tiled BC surface layout")),
        };
        let layout =
            xenora_texture::TiledBcTextureLayout::new(xenora_texture::TiledBcTextureDesc {
                width: width as usize,
                height: height as usize,
                mips: 1,
                layers: 1,
                format: bc_format,
                swizzle,
                pipe_bank_xor: 0,
            })
            .map_err(|_| GraphicsError::Unsupported("tiled BC surface layout"))?;
        if (texture.data.len() as u64).max(texture.shadow_len) as usize != layout.byte_len() {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Prefer the no-copy guest region: wrap it once as a shared
        // `MTLBuffer` and detile directly from those host bytes.
        if let Some(backing) = backing
            && let Some(linear) = Self::try_dense_uma_detile_bc1(&layout, memory, backing)
            && linear.len() == layout.linear_layout().byte_len()
        {
            let content_hash = compute_hash.then(|| Self::sampled_texture_content_hash(&linear));
            return Ok(((texture_format, width, height, linear), content_hash));
        }
        let linear = Self::detile_resource(texture, memory, backing, layout.byte_len(), |tiled| {
            let len = layout.linear_layout().byte_len();
            if let Some(gpu) = Self::try_gpu_detile_bc1(&layout, tiled) {
                if gpu.len() == len {
                    return Ok(gpu);
                }
                Self::note_bc_detile_fallback("GPU detile length mismatch");
            }
            let upload = xenora_texture::TiledBcUpload::new(&layout, tiled)
                .map_err(|_| GraphicsError::Unsupported("tiled BC upload"))?;
            Self::fill_uninit_buffer(
                len,
                GraphicsError::Unsupported("sample allocation"),
                |out| {
                    upload
                        .linearize_cpu_into(0, 0, out)
                        .map_err(|_| GraphicsError::Unsupported("detile BC texture"))
                },
            )
        })?;
        let content_hash = compute_hash.then(|| Self::sampled_texture_content_hash(&linear));
        Ok(((texture_format, width, height, linear), content_hash))
    }

    fn sampled_hash_splitmix64(mut value: u64) -> u64 {
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11ae);
        value ^ (value >> 31)
    }

    /// Content hash of sampled texture bytes.
    ///
    /// MUST stay byte-identical to `sampled_texture_content_hash` in
    /// `crates/cli/src/runner_graphics.rs` (same seeds, word/tail walk and
    /// final mixes) so a future runner cache key can carry this value
    /// instead of rehashing the staged bytes. The vectors in
    /// `sampled_content_hash_matches_runner_vectors` pin the two copies
    /// to independently derived values.
    fn sampled_texture_content_hash(bytes: &[u8]) -> (u64, u64) {
        let state = Self::sampled_hash_seed(bytes.len());
        let state = Self::sampled_hash_update(state, bytes, true);
        Self::sampled_hash_finish(state)
    }

    /// Seed for [`Self::sampled_texture_content_hash`] over a buffer
    /// of `len` bytes whose chunks are hashed incrementally (the
    /// length is mixed in up front, exactly as the one-shot walk).
    fn sampled_hash_seed(len: usize) -> (u64, u64) {
        let len = len as u64;
        (
            0xcbf2_9ce4_8422_2325 ^ len.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            0x8422_2325_cbf2_9ce4 ^ len.rotate_left(31),
        )
    }

    /// Fold one chunk into a seeded sampled-hash state. Word-sized
    /// pieces update exactly as the one-shot walk; the trailing
    /// partial word is the one-shot tail only on the final chunk
    /// (`final_chunk`), and must be absent otherwise — callers chunk
    /// at a multiple of eight bytes so only the last chunk can carry
    /// one. A non-final remainder is a programming error and refuses
    /// loudly instead of silently dropping bytes from the hash.
    fn sampled_hash_update(state: (u64, u64), bytes: &[u8], final_chunk: bool) -> (u64, u64) {
        let (mut lo, mut hi) = state;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
            lo = (lo ^ word).wrapping_mul(0x0000_0100_0000_01b3);
            hi = hi
                .wrapping_add(word.rotate_left(23))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
            hi ^= hi >> 29;
        }
        let remainder = chunks.remainder();
        if final_chunk {
            for &byte in remainder {
                let word = u64::from(byte);
                lo = (lo ^ word).wrapping_mul(0x0000_0100_0000_01b3);
                hi = hi
                    .wrapping_add(word.rotate_left(17))
                    .wrapping_mul(0xbf58_476d_1ce4_e5b9);
            }
        } else {
            assert!(
                remainder.is_empty(),
                "sampled hash non-final chunk of {} bytes carries a {}-byte remainder",
                bytes.len(),
                remainder.len()
            );
        }
        (lo, hi)
    }

    /// Final mixes of a seeded sampled-hash state, unchanged from
    /// the one-shot walk.
    fn sampled_hash_finish(state: (u64, u64)) -> (u64, u64) {
        let (lo, hi) = state;
        (
            Self::sampled_hash_splitmix64(lo),
            Self::sampled_hash_splitmix64(hi ^ lo.rotate_left(27)),
        )
    }

    /// Content stats for the sampled-read trace below: whether any
    /// 4-byte texel differs from the first, the nonzero byte count,
    /// and the first texel zero-padded to 4 bytes. A zero surface is
    /// `(false, 0, [0, 0, 0, 0])`; the splash's decoded pixels are
    /// varied with almost every byte nonzero.
    fn sampled_read_trace_stats(bytes: &[u8]) -> (bool, usize, [u8; 4]) {
        let mut first = [0u8; 4];
        first[..bytes.len().min(4)].copy_from_slice(&bytes[..bytes.len().min(4)]);
        let varied = bytes
            .chunks_exact(4)
            .any(|texel| texel != &first[..texel.len()]);
        let nonzero = bytes.iter().filter(|b| **b != 0).count();
        (varied, nonzero, first)
    }

    /// Bounded trace of hashed sampled reads of guest-backed textures
    /// (the borrowed splash surface and Bink planes): the loader-side
    /// counterpart of the runner's `XENORA_DUMP_SAMPLED_TEXTURE`, which
    /// only fires on the `render_sampled` path and therefore never
    /// observed the explicit-ABI/V44 draws that sample the splash.
    /// First 64 such reads per process log their content hash and
    /// stats, separating a zero source (guest decode/XG copy wrote
    /// zeros into the backing) from a nonzero source blackened
    /// downstream (CBV tint, UVs, sampler). Read-only diagnostics:
    /// the returned bytes and hash are untouched.
    fn note_sampled_read_trace(
        &self,
        resource: GraphicsHandle,
        format: TextureFormat,
        width: u32,
        height: u32,
        bytes: &[u8],
        hash: (u64, u64),
        level: u32,
    ) {
        let Some(base) = self.effective_guest_backing_addr(resource) else {
            return;
        };
        static TRACED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if TRACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 64 {
            return;
        }
        let (varied, nonzero, first) = Self::sampled_read_trace_stats(bytes);
        eprintln!(
            "[PHOENIX-SAMPLED-READ] handle={resource:?} backing={base:#x} fmt={format:?} {width}x{height} level={level} bytes={} hash={:016x}/{:016x} varied={varied} nonzero_bytes={nonzero} first_texel={first:02x?}",
            bytes.len(),
            hash.0,
            hash.1,
        );
    }

    /// Process-wide count of completed sampled reads classified as film
    /// (see `sampled_texture_is_film`). Diagnostic surface only; the
    /// counter advances regardless of the hash registry's byte budget.
    #[allow(dead_code)] // reporting/test API; counter advances regardless
    pub(crate) fn sampled_film_read_count() -> u64 {
        Self::sampled_film_reads().load(std::sync::atomic::Ordering::Relaxed)
    }

    fn sampled_film_reads() -> &'static std::sync::atomic::AtomicU64 {
        static FILM_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        &FILM_READS
    }

    fn note_sampled_film_read() {
        Self::sampled_film_reads().fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Film classification for sampled textures, adapted from victory-bogdy
    /// `refresh_timed` (`runtime/crates/victory-gpu/src/texture.rs`): there a
    /// "film" texture is `desc.swizzle.0 == 0 && desc.mips == 1` (swizzle 0 =
    /// linear layout, single level -- the CPU-drawn movie planes), and it
    /// bypasses the 1-in-8 turn gate (`HASH_EVERY`, frame taken modulo 8 by
    /// address) so it is hashed at every check; a change the write guard
    /// never saw further escalates to hash-every-check for 16 frames
    /// (120 while already unguarded, `unseen_write`).
    ///
    /// Xenora translation: a `Texture2D` resource with `mip_levels == 1`
    /// whose layout is linear -- recorded [`xenora_texture::SwizzleMode::Linear`]
    /// or no swizzle entry at all (absence is the linear path in
    /// `read_sampled_texture_level_inner`, which only detiles resources with
    /// a recorded tiled mode) -- **or** whose contents are guest-CPU-written
    /// through a bound/proven guest backing (`guest_backing_addr`, or a
    /// whole-resource proven GPU-address mapping), whatever swizzle is
    /// recorded. The backing clause is load-bearing for the Bink shape:
    /// borrowed-standard plane textures are created here as Block4KBS-tiled
    /// (`create_borrowed_standard_texture`), so a swizzle-only test
    /// classifies the actual guest-written planes as non-film while an
    /// unbacked committed texture counts as film -- exactly inverted. The
    /// larp oracle's `video_written` planes are fed at their write-back
    /// event and exempt from its turn/byte-budget gates for the same
    /// reason: they change with no Xenora-visible event. Placed/MSAA-registry
    /// resources, which have no entry in `resources`/`swizzle_modes` here,
    /// are never film. Audit of this read path found no turn/stride gate
    /// to exempt (no frame-modulo or address-turn test; the runner cache
    /// key already hashes at every draw in
    /// `crates/cli/src/runner_graphics.rs`): the only cadence gate was the
    /// once-per-frame `sampled_hash_wants_check`, which film reads now
    /// bypass so the hashed staging read runs on every film read. The
    /// shared per-frame byte budget in the handles.rs registry can still
    /// budget-skip *storing* a hash via `record_sampled_hash_check`; the
    /// hash itself is computed on every film read staged here. (That
    /// budget exemption lives in handles.rs, outside this file.)
    fn sampled_texture_is_film(&self, resource: GraphicsHandle) -> bool {
        let Some(texture) = self.resources.get(&resource) else {
            return false;
        };
        if texture.desc.dimension != ResourceDimension::Texture2D || texture.desc.mip_levels != 1 {
            return false;
        }
        self.effective_guest_backing_addr(resource).is_some()
            || matches!(
                self.swizzle_modes.get(&resource),
                None | Some(xenora_texture::SwizzleMode::Linear)
            )
    }

    /// Whether the at-use hash check wants this resource in the current
    /// present frame: at most once per frame per resource/address (larp
    /// `fed_check` cadence; see `SampledHashCheckState` in handles.rs),
    /// unless the resource's guest-write epoch advanced since the
    /// stored check — a CPU-written plane rewrite (Bink writeback)
    /// then re-checks in the same frame instead of serving the
    /// previous frame's hash as current.
    fn sampled_hash_wants_check(&self, resource: GraphicsHandle, level: u32) -> bool {
        let key = (self.sampled_registry_context(), resource.to_u64(), level);
        let epoch = self.guest_write_epoch(resource).unwrap_or(0);
        TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .wants_check(key, self.present_sequence, epoch)
    }

    /// Bytes per texel of a sampled format, from the format's own
    /// level-size table (a 1x1 level is one texel; BC formats report one
    /// block). `1 | 2` is the movie-plane width guess below.
    fn sampled_texel_bytes(format: TextureFormat) -> usize {
        format.level_size(1, 1)
    }

    /// Shape guess for a movie plane, adapted from the native reference port
    /// `textures::awaits_first_write`: one mip, one slice, one or two
    /// bytes a texel (a YUV plane, not a block or RGBA surface). It only
    /// decides which textures the bounded first-write rotation probes;
    /// a wrong guess costs probes, never correctness.
    fn movie_plane_shape(desc: &ResourceDesc, format: Option<TextureFormat>) -> bool {
        desc.dimension == ResourceDimension::Texture2D
            && desc.mip_levels == 1
            && desc.depth_or_array_size == 1
            && format.is_some_and(|format| matches!(Self::sampled_texel_bytes(format), 1 | 2))
    }

    /// The placed-registry form of [`Self::movie_plane_shape`].
    fn placed_movie_plane_shape(entry: &PhoenixV16MsaaEntry) -> bool {
        entry.desc.samples == 1
            && entry.desc.mip_levels == 1
            && !entry.desc.depth
            && TextureFormat::from_dxgi(u32::from_le_bytes(
                entry.desc.clear[..4].try_into().expect("4 format bytes"),
            ))
            .is_some_and(|format| matches!(Self::sampled_texel_bytes(format), 1 | 2))
    }

    /// Whether a sampled texture has the movie-plane shape: a one-mip
    /// texture of one or two bytes a texel that no unordered-access state
    /// marks writable by a dispatch.
    fn sampled_texture_awaits_first_write(&self, resource: GraphicsHandle) -> bool {
        if !tex_hash_first_write_enabled() {
            return false;
        }
        if let Some(texture) = self.resources.get(&resource) {
            return texture.state.0 & ResourceStates::UNORDERED_ACCESS.0 == 0
                && Self::movie_plane_shape(&texture.desc, texture.texture_format);
        }
        self.phoenix_v16_msaa
            .get(&resource)
            .is_some_and(Self::placed_movie_plane_shape)
    }

    /// Whether a live UAV view names this resource (the view-level write
    /// watch). A resource whose state already says UNORDERED_ACCESS is
    /// answered without a scan; otherwise the heap scan is cached per
    /// present frame and descriptor generation by the side registry.
    fn sampled_resource_has_uav(&self, resource: GraphicsHandle) -> bool {
        if self
            .resources
            .get(&resource)
            .is_some_and(|texture| texture.state.0 & ResourceStates::UNORDERED_ACCESS.0 != 0)
        {
            return true;
        }
        let context = self.sampled_registry_context();
        let generation = descriptor_slot_generation();
        let frame = self.present_sequence;
        let mut registry = TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = registry.uav_resources(context, generation, frame, || {
            let mut resources = Vec::new();
            for heap in self.descriptor_heaps.values() {
                heap.slots.visit(|descriptor| match descriptor {
                    Descriptor::Uav { resource, .. }
                    | Descriptor::TypedBufferUav { resource, .. }
                    | Descriptor::RawBufferUav { resource, .. } => {
                        resources.push(resource.to_u64());
                    }
                    _ => {}
                });
            }
            resources
        });
        index.binary_search(&resource.to_u64()).is_ok()
    }

    /// Admission for one first-write/hot probe this frame. The rotation in
    /// `FirstWriteProbeBudget` (handles.rs) admits one probe per resource
    /// per frame, at most `XENORA_TEX_FIRST_WRITE_PROBES`, resuming after
    /// the last admitted key.
    fn sampled_first_write_probe_wants(&self, resource: GraphicsHandle, level: u32) -> bool {
        if !tex_hash_first_write_enabled() {
            return false;
        }
        let key = (self.sampled_registry_context(), resource.to_u64(), level);
        TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .wants_first_write_probe(key, self.present_sequence, |handle| {
                let handle = GraphicsHandle::from_u64(handle);
                !self.sampled_texture_is_film(handle)
                    && self.sampled_texture_awaits_first_write(handle)
            })
    }

    /// Record one at-use check against the stored hash. The bytes the
    /// caller already staged are never touched, so live-read semantics
    /// (guest-backed/Bink planes) are preserved exactly. Besides the
    /// mismatch doubt below, this updates the first-write tracking: the
    /// first sight (and whether it was blank), every later content change,
    /// and the observed-change count the freshness key and epoch
    /// publication consume.
    fn record_sampled_hash_check(
        &self,
        resource: GraphicsHandle,
        level: u32,
        len: u64,
        hash: (u64, u64),
        blank: bool,
        probe: bool,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        let key = (self.sampled_registry_context(), resource.to_u64(), level);
        let frame = self.present_sequence;
        let uav = probe && self.sampled_resource_has_uav(resource);
        let record = TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(
                key,
                frame,
                len,
                hash,
                self.guest_write_epoch(resource).unwrap_or(0),
                blank,
                probe,
                uav,
            );
        if let TexHashOutcome::Mismatch { doubt_until_frame } = record.outcome
            && TEX_HASH_SAID.fetch_add(1, Relaxed) < TEX_HASH_SAID_BOUND
        {
            eprintln!(
                "[TEX-HASH] sampled bytes changed since last check at use: handle={:#x} frame={frame} len={len} doubt_until_frame={doubt_until_frame} mismatch_total={} (live-read bytes returned unchanged)",
                resource.to_u64(),
                sampled_hash_mismatch_count(),
            );
        }
        if record.first_write
            && TEX_HASH_FIRST_WRITE_SAID.fetch_add(1, Relaxed) < TEX_HASH_SAID_BOUND
        {
            eprintln!(
                "[TEX-PLANE] first write observed: handle={:#x} frame={frame} blank_at_first_read={} len={len} observed_writes={} (content changed without an epoch-visible store; the epoch is published at the next scheduler slice)",
                resource.to_u64(),
                record.first_blank,
                record.observed_writes,
            );
        }
    }

    /// Common sample readback for ordinary and explicit-ABI render paths.
    ///
    /// The first read of a resource in a present frame — or the first
    /// read after its guest-write epoch advanced (a CPU-written plane
    /// rewrite, Bink writeback shape) — goes through the hashed staging
    /// read and records the at-use hash check above
    /// (reusing that read's content hash, nothing is re-read or
    /// rehashed); repeat reads in the same frame at the same epoch
    /// take the legacy path and pay nothing for the hash.
    /// Film-classified textures (see
    /// `sampled_texture_is_film`) are exempt from that once-per-frame
    /// downsampling: every film read takes the hashed path and advances
    /// `sampled_film_read_count`. Either way the returned bytes are
    /// exactly what the inner read produced.
    fn read_sampled_texture_level(
        &self,
        resource: GraphicsHandle,
        memory: &GuestMemory,
        format: TextureFormat,
        level: u32,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        let (format, width, height, bytes, _) =
            self.read_sampled_texture_level_with_hash(resource, memory, format, level)?;
        Ok((format, width, height, bytes))
    }

    /// As `read_sampled_texture_level`, also returning the content
    /// hash the read already computed when it took the hashed path
    /// (`Some` for film reads and first-read-per-frame checks; `None`
    /// on the legacy repeat-read path, which computes no hash). The
    /// hash is carried into `TextureView::content_hash` at the
    /// loader's film/read sites so backends key sampled-texture
    /// caches on it instead of rehashing the staged bytes.
    fn read_sampled_texture_level_with_hash(
        &self,
        resource: GraphicsHandle,
        memory: &GuestMemory,
        format: TextureFormat,
        level: u32,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>, Option<(u64, u64)>), GraphicsError> {
        let film = self.sampled_texture_is_film(resource);
        // A movie plane with no observed write yet (or changed recently) is
        // probed on every use, bounded by the per-frame rotation, even when
        // the once-per-frame gate below would skip it: the guest rewrites it
        // in place with no counted store, so only its content can show the
        // write. Film textures already hash on every read and do not spend a
        // rotation slot.
        let probe = !film && self.sampled_first_write_probe_wants(resource, level);
        if film || probe || self.sampled_hash_wants_check(resource, level) {
            let (sampled, hash) =
                self.read_sampled_texture_level_hashed(resource, memory, format, level)?;
            self.note_sampled_read_trace(
                resource, sampled.0, sampled.1, sampled.2, &sampled.3, hash, level,
            );
            let blank = sampled.3.iter().all(|&byte| byte == 0);
            self.record_sampled_hash_check(
                resource,
                level,
                sampled.3.len() as u64,
                hash,
                blank,
                probe,
            );
            if film {
                Self::note_sampled_film_read();
            }
            Ok((sampled.0, sampled.1, sampled.2, sampled.3, Some(hash)))
        } else {
            let sampled = self
                .read_sampled_texture_level_inner(resource, memory, format, level, false)?
                .0;
            Ok((sampled.0, sampled.1, sampled.2, sampled.3, None))
        }
    }

    /// As `read_sampled_texture_level`, also returning the content hash
    /// `(hash_lo, hash_hi)` of the final linear bytes, computed in this
    /// staging call while the freshly filled buffer is cache-hot, so a
    /// caller needing a cache key does not rehash the whole texture.
    ///
    /// Consumed at use by `read_sampled_texture_level`'s first-read-per-
    /// frame hash check (see `record_sampled_hash_check`); repeat reads
    /// in the same frame still take the legacy `compute_hash: false`
    /// path and pay nothing for the hash. The value is threaded to
    /// backends through `TextureView::content_hash` (populated at the
    /// film/read sites in this file, the three
    /// `resolve_explicit_abi_sampled` tuple sites in `submit_sync.rs`,
    /// and the `Srv` arm in `phoenix_v44_parts/impl_v46.rs` via
    /// `PhoenixV44ResolvedTexture::content_hash`); the null-SRV and
    /// PhoenixV17 arms construct their bytes outside this read and
    /// carry `None`. The remaining step is the runner's:
    /// `sampled_texture_key` in `crates/cli/src/runner_graphics.rs`
    /// (sibling-owned) should prefer `TextureView::sampled_content_hash()`
    /// / `PhoenixV44ResolvedTexture::content_hash` over
    /// `sampled_texture_content_hash(tex.bytes)`, hashing locally only
    /// on `None`. A truly per-byte fused hash during the guest copy
    /// would additionally need changes in `GuestMemory::read_bytes` /
    /// `read_resource_with_backing`, also outside this file.
    #[allow(dead_code)]
    pub(crate) fn read_sampled_texture_level_hashed(
        &self,
        resource: GraphicsHandle,
        memory: &GuestMemory,
        format: TextureFormat,
        level: u32,
    ) -> Result<((TextureFormat, u32, u32, Vec<u8>), (u64, u64)), GraphicsError> {
        let (sampled, content_hash) =
            self.read_sampled_texture_level_inner(resource, memory, format, level, true)?;
        Ok((
            sampled,
            content_hash.expect("inner computes hash when requested"),
        ))
    }

    fn read_sampled_texture_level_inner(
        &self,
        resource: GraphicsHandle,
        memory: &GuestMemory,
        format: TextureFormat,
        level: u32,
        compute_hash: bool,
    ) -> Result<((TextureFormat, u32, u32, Vec<u8>), Option<(u64, u64)>), GraphicsError> {
        // PHOENIX_V70_PLACED_FMT10: placed resources retained by the V16/V36.8
        // placement path live in phoenix_v16_msaa, not resources; read their
        // single level directly from the placed guest VA range.
        if !self.resources.contains_key(&resource) {
            if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
                if entry.desc.samples != 1 || level != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let w = u32::try_from(entry.desc.width)
                    .map_err(|_| GraphicsError::InvalidDescriptor)?;
                let h = u32::try_from(entry.desc.height)
                    .map_err(|_| GraphicsError::InvalidDescriptor)?;
                let size = format.level_size(w, h);
                if size > entry.desc.bytes as usize {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                // PHOENIX producer->consumer identity: a placed entry the
                // retained-token draw/clear paths produced (in-place draw
                // stamps draw_seq; BGRA/RGBA retained draws require the
                // clear mask) holds its pixels only in the Metal token —
                // the guest VA range below was never written by those
                // draws, so reading it samples a black shadow of a drawn
                // target. Read the token back when it is the producer and
                // its bytes match the requested level size; CPU-written
                // placements (neither stamp set) keep the guest-VA read.
                let token_produced =
                    entry.phoenix_v36_8_draw_seq > 0 || entry.phoenix_v368_clear_mask & 4 != 0;
                if token_produced {
                    if let Some(read) = self.phoenix_v369_alpha_read.as_ref() {
                        let bytes = read(&entry.token)?;
                        if bytes.len() == size {
                            let content_hash =
                                compute_hash.then(|| Self::sampled_texture_content_hash(&bytes));
                            return Ok(((format, w, h, bytes), content_hash));
                        }
                    }
                }
                // Block4KBS detile sub-branch for placed entries (audit
                // P0-2(ii)): `feed_bink_plane` records the layout word
                // (guest 0x105 = Block4KBS, in `swizzle_modes`) on a
                // single-sample DXGI 61/65 entry at the plane base after
                // proving the tiled-size window and a readable span.
                // Only a recorded Block4KBS layout detiles here — an
                // unrecorded placed entry keeps the linear guest read
                // below, so incidental size coincidences never misdetile.
                if self.swizzle_modes.get(&resource)
                    == Some(&xenora_texture::SwizzleMode::Block4KBS)
                    && format == TextureFormat::R8Unorm
                    && entry.desc.mip_levels == 1
                    && !entry.desc.depth
                    && matches!(
                        u32::from_le_bytes(entry.desc.clear[..4].try_into().unwrap()),
                        61 | 65
                    )
                {
                    let detile_layout =
                        xenora_texture::TiledSurfaceLayout::new(xenora_texture::TiledSurfaceDesc {
                            width: w as usize,
                            height: h as usize,
                            element: xenora_texture::ElementLayout::from_bytes(1)
                                .map_err(|_| GraphicsError::InvalidDescriptor)?,
                            swizzle: xenora_texture::SwizzleMode::Block4KBS,
                            pipe_bank_xor: 0,
                        })
                        .map_err(|_| GraphicsError::Unsupported("tiled surface layout"))?;
                    let tiled_len = detile_layout.tiled_byte_len();
                    if tiled_len > entry.desc.bytes as usize {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let detile_base = entry.desc.base;
                    let linear = Self::read_and_detile_tiled_scratch(
                        tiled_len,
                        |buf| {
                            memory
                                .read_bytes(detile_base, buf)
                                .map_err(|_| GraphicsError::InvalidDescriptor)
                        },
                        |tiled| {
                            Self::fill_uninit_buffer(
                                detile_layout.linear_byte_len(),
                                GraphicsError::Unsupported("sample allocation"),
                                |buf| {
                                    detile_layout
                                        .detile_into(tiled, buf)
                                        .map_err(|_| GraphicsError::Unsupported("detile texture"))
                                },
                            )
                        },
                    )?;
                    let content_hash =
                        compute_hash.then(|| Self::sampled_texture_content_hash(&linear));
                    return Ok(((format, w, h, linear), content_hash));
                }
                let base = entry.desc.base;
                let bytes = Self::fill_uninit_buffer(
                    size,
                    GraphicsError::Unsupported("sample allocation"),
                    |buf| {
                        memory
                            .read_bytes(base, buf)
                            .map_err(|_| GraphicsError::InvalidDescriptor)
                    },
                )?;
                let content_hash = compute_hash.then(|| Self::sampled_texture_content_hash(&bytes));
                return Ok(((format, w, h, bytes), content_hash));
            }
        }
        let texture = self
            .resources
            .get(&resource)
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if texture.desc.dimension != ResourceDimension::Texture2D
            || texture.desc.depth_or_array_size != 1
            || texture.texture_format != Some(format)
            || level >= u32::from(texture.desc.mip_levels)
            || level >= 32
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let full_width =
            u32::try_from(texture.desc.width).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let full_height = texture.desc.height;
        let (width, height) = TextureFormat::level_extent(full_width, full_height, level);
        // CPU-written textures (the Bink movie planes are the canonical
        // case) keep changing in guest memory after creation, so a sampled
        // read must observe the current guest bytes, not the creation-time
        // shadow. A bound backing (borrowed-standard, CLXVI, or placed via
        // creation) already live-reads through `read_resource`. The
        // remaining provable source is an explicit whole-resource
        // GPU-address mapping: `proven_mapped_guest_backing` resolves only
        // for an unbound, never-render-produced texture, so contents a
        // render target produced stay on the host shadow.
        let backing = self.effective_guest_backing_addr(resource);
        if let Some(&swizzle) = self.swizzle_modes.get(&resource) {
            if level != 0 || texture.desc.mip_levels != 1 {
                return Err(GraphicsError::Unsupported(
                    "unverified tiled subresource layout",
                ));
            }
            if matches!(
                format,
                TextureFormat::Bc1Unorm | TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm
            ) {
                return self.read_tiled_bc_sampled(
                    texture,
                    memory,
                    backing,
                    swizzle,
                    format,
                    width,
                    height,
                    compute_hash,
                );
            }
            if !matches!(
                format,
                TextureFormat::Rgba8Unorm | TextureFormat::R8Unorm | TextureFormat::A8Unorm
            ) {
                return Err(GraphicsError::Unsupported(
                    "unverified tiled subresource layout",
                ));
            }
            let layout =
                xenora_texture::TiledSurfaceLayout::new(xenora_texture::TiledSurfaceDesc {
                    width: width as usize,
                    height: height as usize,
                    element: xenora_texture::ElementLayout::from_bytes(
                        if matches!(format, TextureFormat::R8Unorm | TextureFormat::A8Unorm) {
                            1
                        } else {
                            4
                        },
                    )
                    .map_err(|_| GraphicsError::InvalidDescriptor)?,
                    swizzle,
                    pipe_bank_xor: 0,
                })
                .map_err(|_| GraphicsError::Unsupported("tiled surface layout"))?;
            if (texture.data.len() as u64).max(texture.shadow_len) as usize
                != layout.tiled_byte_len()
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            // Freshness note: this read deliberately does NOT skip the
            // live guest read/detile when `guest_write_epoch` is unchanged.
            // The epoch only counts writes Xenora observes (guest-CPU
            // stores inside `with_guest_write_epochs` scopes for resources
            // bound at scope entry, plus the `note_guest_write` call sites);
            // a host write straight into guest memory (the shape pinned by
            // `guest_backed_tiled_plane_is_film_and_rehashes_every_read`)
            // leaves it unchanged, so the content hash/live read remains
            // the freshness authority for film planes.
            let linear = Self::detile_resource(
                texture,
                memory,
                backing,
                layout.tiled_byte_len(),
                |tiled| {
                    Self::fill_uninit_buffer(
                        layout.linear_byte_len(),
                        GraphicsError::Unsupported("sample allocation"),
                        |buf| {
                            layout
                                .detile_into(tiled, buf)
                                .map_err(|_| GraphicsError::Unsupported("detile texture"))
                        },
                    )
                },
            )?;
            let content_hash = compute_hash.then(|| Self::sampled_texture_content_hash(&linear));
            return Ok(((format, width, height, linear), content_hash));
        }
        let size = format.level_size(width, height);
        let offset = format.level_offset(full_width, full_height, level);
        if offset
            .checked_add(size)
            .is_none_or(|end| end > (texture.data.len() as u64).max(texture.shadow_len) as usize)
        {
            return Err(GraphicsError::IndexOutOfRange);
        }
        // Copy+hash fusion for the linear level: when a hash is
        // required, copy the level in 64 KiB chunks (a multiple of
        // eight, so only the last chunk can carry the hash tail) and
        // fold each chunk into the hash immediately after its copy,
        // instead of re-walking the copied buffer. The read is still
        // live on every call (no caching is introduced, for film
        // planes or any other texture) and the hashed bytes are
        // exactly the returned bytes, chunk by chunk. The tiled and
        // BC detile returns above keep their one-shot hash: their
        // fills are scattered detiles, not sequential copies, so
        // there is no single pass to fuse into there.
        const SAMPLED_COPY_HASH_CHUNK: usize = 64 * 1024;
        let (bytes, content_hash) = if compute_hash {
            let mut hash_state = Self::sampled_hash_seed(size);
            let chunk_count = size.div_ceil(SAMPLED_COPY_HASH_CHUNK);
            let bytes = Self::fill_uninit_buffer(
                size,
                GraphicsError::Unsupported("sample allocation"),
                |buf| {
                    for (index, chunk) in buf.chunks_mut(SAMPLED_COPY_HASH_CHUNK).enumerate() {
                        Self::read_resource_with_backing(
                            texture,
                            memory,
                            offset + index * SAMPLED_COPY_HASH_CHUNK,
                            chunk,
                            backing,
                        )?;
                        hash_state =
                            Self::sampled_hash_update(hash_state, chunk, index + 1 == chunk_count);
                    }
                    Ok(())
                },
            )?;
            (bytes, Some(Self::sampled_hash_finish(hash_state)))
        } else {
            let bytes = Self::fill_uninit_buffer(
                size,
                GraphicsError::Unsupported("sample allocation"),
                |buf| Self::read_resource_with_backing(texture, memory, offset, buf, backing),
            )?;
            (bytes, None)
        };
        Ok(((format, width, height, bytes), content_hash))
    }

    /// Whether a root signature declares both an SRV and a sampler table.
    pub(crate) fn root_signature_has_srv_and_sampler(&self, root_sig: GraphicsHandle) -> bool {
        self.root_signatures
            .get(&root_sig)
            .is_some_and(|layout| layout.srv.is_some() && layout.sampler.is_some())
    }

    /// Shape gate for the executable sparse-texture form: DXGI 65
    /// (A8_UNORM), srv dimension 2 (TEXTURE2D), nonzero extent within the
    /// sampled-texture limits, and a byte length of exactly one byte per
    /// texel. Anything else is honestly unsupported, never zero-filled.
    fn sparse_a8_texture_shape(
        bytes: u64,
        format: u32,
        dimension: u32,
        width: u32,
        height: u32,
    ) -> Result<(), GraphicsError> {
        if format != 65 || dimension != 2 {
            return Err(GraphicsError::Unsupported(
                "sparse texture SRV execution supports only DXGI 65 (A8_UNORM) TEXTURE2D views",
            ));
        }
        // Bound by the DXGI maximum texture dimension, not the loader's
        // 64-wide software-fixture cap: the measured sparse shape is
        // 128x1, and `bytes == width*height` over a verified live span
        // already bounds the expansion allocation below.
        const MAX_SPARSE_A8_DIMENSION: u32 = 16384;
        if !(1..=MAX_SPARSE_A8_DIMENSION).contains(&width)
            || !(1..=MAX_SPARSE_A8_DIMENSION).contains(&height)
        {
            return Err(GraphicsError::Unsupported(
                "sparse A8 texture extent outside the sampled-texture limits",
            ));
        }
        let texels = u64::from(width) * u64::from(height);
        if bytes != texels {
            return Err(GraphicsError::Unsupported(
                "sparse A8 texture byte extent does not match width*height at 1 byte per texel",
            ));
        }
        Ok(())
    }

    /// Read the executable sparse A8 strip live from guest memory and
    /// expand it to RGBA8 exactly like the Phoenix V36.9 alpha sample
    /// (`phoenix_v369_sample_alpha`): alpha is preserved, RGB stays zero.
    /// The span was proven live at view creation; a span that no longer
    /// reads back fails `InvalidDescriptor` here instead of sampling
    /// fabricated texels. This is the measured wave-29/30 shape admitted
    /// by the TEXRAW-SPARSE arm in the loader views (fmt65, 128x1).
    fn read_sparse_texture_srv_level(
        memory: &GuestMemory,
        address: u64,
        bytes: u64,
        format: u32,
        dimension: u32,
        width: u32,
        height: u32,
    ) -> Result<(TextureFormat, u32, u32, Vec<u8>), GraphicsError> {
        Self::sparse_a8_texture_shape(bytes, format, dimension, width, height)?;
        if address == 0 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let size = usize::try_from(bytes).map_err(|_| GraphicsError::InvalidDescriptor)?;
        let raw = Self::fill_uninit_buffer(
            size,
            GraphicsError::Unsupported("sparse A8 sample allocation"),
            |buf| {
                memory
                    .read_bytes(address, buf)
                    .map_err(|_| GraphicsError::InvalidDescriptor)
            },
        )?;
        Ok((
            TextureFormat::Rgba8Unorm,
            width,
            height,
            phoenix_v369_expand_alpha(&raw),
        ))
    }

    /// Resolve a sampled 2D texture and sampler when an explicit-ABI pipeline
    /// declares `texture_bindings`, detiling tiled resources when recorded.
    fn resolve_explicit_abi_sampled(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        abi: &GraphicsAbi,
    ) -> Result<
        Option<(
            TextureFormat,
            u32,
            u32,
            Vec<u8>,
            Option<(u64, u64)>,
            SamplerDesc,
            // Levels in the view from `mip_level`, and the guest level the
            // bytes were read from. See `TextureView`.
            u32,
            u32,
        )>,
        GraphicsError,
    > {
        if abi.texture_bindings.is_empty() {
            return Ok(None);
        }
        if abi.texture_bindings.len() != 1
            || abi.texture_bindings[0].texture != 0
            || abi.texture_bindings[0].sampler_index != 0
        {
            return Err(GraphicsError::Unsupported(
                "explicit ABI texture/sampler slot subset",
            ));
        }
        let (_, root_signature) = bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv_req = root_signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let sampler_req = root_signature
            .sampler
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_binding(bindings, srv_req, bindings.srv_heap)?;
        let sampler = self.resolve_binding(bindings, sampler_req, bindings.sampler_heap)?;
        let Descriptor::Sampler(mut sampler) = sampler else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (format, width, height, bytes, content_hash, mip_levels, mip_level) = match srv {
            Descriptor::NullSrv { dimension, format } => {
                if !dimension.supports_texture2d_sample() || !float_sample_compatible_format(format)
                {
                    return Err(GraphicsError::Unsupported(
                        "null SRV is incompatible with the 2D float sample pipeline",
                    ));
                }
                sampler.border_color = [0.0; 4];
                (TextureFormat::Rgba8Unorm, 1, 1, vec![0; 4], None, 1, 0)
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 87,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                let (f, w, h, b) =
                    self.phoenix_v370_sample_bgra(resource, root_signature.device, memory)?;
                (f, w, h, b, None, 1, 0)
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 65,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                let (f, w, h, b) =
                    self.phoenix_v369_sample_alpha(resource, root_signature.device, memory)?;
                (f, w, h, b, None, 1, 0)
            }
            Descriptor::Srv {
                resource,
                format,
                level,
            } => {
                // Placed/msaa-registry resources have no entry in the
                // ordinary resource store; like the PhoenixV17MsaaSrv arms
                // above, they skip the ordinary state check (lifetime is
                // proven by registry presence + read_sampled_texture_level).
                let state = if self.phoenix_v16_msaa.contains_key(&resource) {
                    ResourceStates::COMMON.0
                } else {
                    self.resources
                        .get(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?
                        .state
                        .0
                };
                if state != ResourceStates::COMMON.0
                    && (state & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                        || state & !READ_STATES != 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                // Levels this view can still reach from `level`: the SRV
                // names the most detailed level, and the sampler's LOD is
                // relative to it.
                let mip_levels = if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
                    entry.desc.mip_levels.saturating_sub(level).max(1)
                } else {
                    u32::from(
                        self.resources
                            .get(&resource)
                            .ok_or(GraphicsError::InvalidResourceHandle)?
                            .desc
                            .mip_levels,
                    )
                    .saturating_sub(level)
                    .max(1)
                };
                let (format, width, height, bytes, content_hash) =
                    self.read_sampled_texture_level_with_hash(resource, memory, format, level)?;
                (
                    format,
                    width,
                    height,
                    bytes,
                    content_hash,
                    mip_levels,
                    level,
                )
            }
            Descriptor::SparseTextureSrv {
                _address: address,
                _bytes: bytes_len,
                _format: tex_format,
                _dimension: dimension,
                _width: width,
                _height: height,
            } => {
                let (format, width, height, bytes) = Self::read_sparse_texture_srv_level(
                    memory, address, bytes_len, tex_format, dimension, width, height,
                )?;
                (format, width, height, bytes, None, 1, 0)
            }
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        Ok(Some((
            format,
            width,
            height,
            bytes,
            content_hash,
            sampler,
            mip_levels,
            mip_level,
        )))
    }

    /// Resolve constant-buffer streams declared by an explicit-ABI pipeline
    /// from bound root constants, root CBVs, or descriptor-table CBVs.
    fn resolve_explicit_abi_constants(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        device: GraphicsHandle,
        declared: &[xenora_shader::ConstantBuffer],
    ) -> Result<Vec<AbiBufferStream>, GraphicsError> {
        if declared.is_empty() {
            return Ok(Vec::new());
        }
        let (_, layout) = bindings
            .root_signature
            .as_ref()
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let mut streams = Vec::with_capacity(declared.len());
        for cb in declared {
            let need = cb.size as usize;
            let mut resolved = None;

            // 1. Root 32-bit constants.
            for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                if matches!(param.binding, Binding::Constants { .. })
                    && let Some(vals) = bindings.root_constants.get(&param_idx)
                {
                    let mut bytes = vec![0u8; need];
                    for (i, word) in vals.iter().enumerate() {
                        let off = i * 4;
                        if off + 4 <= need {
                            bytes[off..off + 4].copy_from_slice(&word.to_le_bytes());
                        }
                    }
                    resolved = Some(bytes);
                    break;
                }
            }

            // 2. Root CBV descriptor (`SetGraphicsRootConstantBufferView`).
            if resolved.is_none() {
                for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                    if matches!(param.binding, Binding::Descriptor { kind: 2, .. })
                        && let Some(&va) = bindings.root_cbvs.get(&param_idx)
                    {
                        let (res_handle, offset) =
                            self.translate_gpu_address(device, va, u64::from(cb.size))?;
                        let res = self
                            .resources
                            .get(&res_handle)
                            .ok_or(GraphicsError::InvalidResourceHandle)?;
                        let mut bytes = vec![0u8; need];
                        Self::read_resource(res, memory, offset as usize, &mut bytes)?;
                        resolved = Some(bytes);
                        break;
                    }
                }
            }

            // 3. Descriptor table CBV (including 128-byte experimental CBVs).
            if resolved.is_none()
                && let Some(heap_id) = bindings.srv_heap
                && let Some(heap) = self.descriptor_heaps.get(&heap_id)
            {
                for (param_idx, param) in layout.model.parameters.iter().enumerate() {
                    let Binding::Table(ranges) = &param.binding else {
                        continue;
                    };
                    if ranges.iter().all(|r| r.kind != 2) {
                        continue;
                    }
                    let Some(base) = bindings.tables[param_idx] else {
                        continue;
                    };
                    if bindings.table_revisions[param_idx] != Some(heap.revision) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    // The base may be a pooled shared-index handle, so decode
                    // it through the live heap ranges like every other bind.
                    let Some((table_heap, base_index)) = self.decode_gpu_descriptor_handle(base.0)
                    else {
                        continue;
                    };
                    if table_heap.id != heap_id {
                        continue;
                    }
                    // Resolve each CBV range at its own start offset, exactly
                    // as the table layout declares it (APPEND included).
                    let mut cursor = 0u32;
                    for range in ranges {
                        let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                            cursor
                        } else {
                            range.offset
                        };
                        cursor = start
                            .checked_add(range.count)
                            .ok_or(GraphicsError::InvalidDescriptor)?;
                        if range.kind != 2 {
                            continue;
                        }
                        let Some(slot) = base_index.checked_add(start) else {
                            continue;
                        };
                        if let Some(Descriptor::Cbv {
                            resource,
                            offset,
                            size: cbv_size,
                        }) = heap.slots.get(slot as usize)
                        {
                            let res = self
                                .resources
                                .get(&resource)
                                .ok_or(GraphicsError::InvalidResourceHandle)?;
                            if (cbv_size as usize) < need || res.device != device {
                                return Err(GraphicsError::InvalidDescriptor);
                            }
                            let mut bytes = vec![0u8; need];
                            Self::read_resource(res, memory, offset as usize, &mut bytes)?;
                            resolved = Some(bytes);
                            break;
                        }
                    }
                    if resolved.is_some() {
                        break;
                    }
                }
            }

            let bytes = resolved.ok_or(GraphicsError::InvalidDescriptor)?;
            streams.push(AbiBufferStream {
                slot: cb.slot,
                bytes,
            });
        }
        Ok(streams)
    }

    /// Copy the intersection of two packed RGBA images from their top left.
    fn copy_rgba_rows(source: &[u8], source_width: usize, target: &mut [u8], target_width: usize) {
        let source_stride = source_width * 4;
        let target_stride = target_width * 4;
        let copy_bytes = source_stride.min(target_stride);
        for (source_row, target_row) in source
            .chunks_exact(source_stride)
            .zip(target.chunks_exact_mut(target_stride))
        {
            target_row[..copy_bytes].copy_from_slice(&source_row[..copy_bytes]);
        }
    }

    /// Decode three indices from the bound view and apply the signed base vertex.
    fn resolve_triangle_indices(
        memory: &GuestMemory,
        (index_res, index_offset, format): (&GraphicsResource, usize, IndexFormat),
        (start, base_vertex): (u32, i32),
    ) -> Result<[usize; 3], GraphicsError> {
        let size = format.size();
        let mut raw_indices = [0u8; 12];
        let raw_indices = &mut raw_indices[..3 * size];
        let first = (start as usize)
            .checked_mul(size)
            .and_then(|bytes| bytes.checked_add(index_offset))
            .ok_or(GraphicsError::IndexOutOfRange)?;
        Self::read_resource(index_res, memory, first, raw_indices)?;
        let mut indices = [0; 3];
        for (vertex, encoded) in indices.iter_mut().zip(raw_indices.chunks_exact(size)) {
            let index = match format {
                IndexFormat::R16Uint => u32::from(u16::from_le_bytes(encoded.try_into().unwrap())),
                IndexFormat::R32Uint => u32::from_le_bytes(encoded.try_into().unwrap()),
            };
            *vertex = usize::try_from(i64::from(index) + i64::from(base_vertex))
                .map_err(|_| GraphicsError::IndexOutOfRange)?;
        }
        Ok(indices)
    }

    /// Fetch the float4 position of each vertex selected by the index view.
    fn fetch_indexed_positions(
        &self,
        memory: &GuestMemory,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        index_view: (&GraphicsResource, usize, IndexFormat),
        index_range: (u32, i32),
    ) -> Result<[[f32; 4]; 3], GraphicsError> {
        let vertex_res = vertex_resource
            .and_then(|handle| self.resources.get(&handle))
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vertex_stride < 16 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        // Preserve flat draws' binding validation before reading index data.
        let indices = Self::resolve_triangle_indices(memory, index_view, index_range)?;
        let mut vertices = [[0.0f32; 4]; 3];
        for (row, vertex) in vertices.iter_mut().zip(indices) {
            let at = vertex
                .checked_mul(vertex_stride)
                .and_then(|bytes| bytes.checked_add(vertex_offset))
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let mut raw = [0u8; 16];
            Self::read_resource(vertex_res, memory, at, &mut raw)?;
            for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                *value = f32::from_le_bytes(*bytes);
            }
        }
        Ok(vertices)
    }

    /// Reject a sampled texture on another device or bound as the target.
    fn validate_sampled_texture_binding(
        &self,
        bindings: &TableBindings,
        signature: &RootSignature,
        device: GraphicsHandle,
        target: Option<GraphicsHandle>,
    ) -> Result<(), GraphicsError> {
        let srv_req = signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_binding(bindings, srv_req, bindings.srv_heap)?;
        // A null view owns no resource, but its declared dimension and format
        // still have to match the executing sample contract. Descriptor
        // creation accepts every documented dimension; shader binding does not.
        if let Descriptor::NullSrv { dimension, format } = srv {
            if !dimension.supports_texture2d_sample() {
                return Err(GraphicsError::Unsupported(
                    "null SRV dimension is incompatible with the 2D texture sample binding",
                ));
            }
            if !float_sample_compatible_format(format) {
                return Err(GraphicsError::Unsupported(
                    "null SRV format is incompatible with the 2D float sample binding",
                ));
            }
            return Ok(());
        }
        if let Descriptor::PhoenixV17MsaaSrv {
            resource,
            format: 87,
        } = srv
        {
            if target == Some(resource)
                || self.phoenix_v370_color_entry(resource, 87)?.device != device
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            return Ok(());
        }
        if let Descriptor::PhoenixV17MsaaSrv {
            resource,
            format: 65,
        } = srv
        {
            if target == Some(resource) || self.phoenix_v369_alpha_entry(resource)?.device != device
            {
                return Err(GraphicsError::InvalidDescriptor);
            }
            return Ok(());
        }
        if let Descriptor::SparseTextureSrv {
            _bytes,
            _format,
            _dimension,
            _width,
            _height,
            ..
        } = srv
        {
            // No owning resource exists to check a device against, so the
            // bound SRV heap's device is the provenance check available:
            // a sparse view written for one device must not sample on
            // another. The shape gate itself runs without guest memory
            // here (preflight); the live read revalidates it at draw.
            Self::sparse_a8_texture_shape(_bytes, _format, _dimension, _width, _height)?;
            let heap_ok = bindings
                .srv_heap
                .and_then(|heap| self.descriptor_heaps.get(&heap))
                .is_some_and(|heap| heap.device == device);
            if !heap_ok {
                return Err(GraphicsError::InvalidDescriptor);
            }
            return Ok(());
        }
        let Descriptor::Srv { resource, .. } = srv else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        if target == Some(resource) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if self.resource_device(resource)? != device {
            return Err(GraphicsError::Unsupported(
                "sampled texture belongs to another device",
            ));
        }
        Ok(())
    }

    /// Validate every position and texture coordinate before a list renders.
    fn preflight_textured_vertices(
        &self,
        memory: &GuestMemory,
        vertex_view: (Option<GraphicsHandle>, usize, usize),
        indices: [usize; 3],
        software: bool,
    ) -> Result<(), GraphicsError> {
        let (positions, texcoords) = self.fetch_textured_vertices(memory, vertex_view, indices)?;
        if positions
            .iter()
            .chain(&texcoords)
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        if software && positions.iter().any(|position| position[3] != 1.0) {
            return Err(GraphicsError::Unsupported(
                "software textured draw with w other than 1",
            ));
        }
        Ok(())
    }

    /// Read the position and texture coordinate for each selected vertex.
    fn fetch_textured_vertices(
        &self,
        memory: &GuestMemory,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        vertex_indices: [usize; 3],
    ) -> Result<TexturedTriangleVertices, GraphicsError> {
        let vertex_res = vertex_resource
            .and_then(|handle| self.resources.get(&handle))
            .ok_or(GraphicsError::InvalidResourceHandle)?;
        if vertex_stride < 32 {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let mut positions = [[0.0f32; 4]; 3];
        let mut texcoords = [[0.0f32; 4]; 3];
        for ((position, texcoord), vertex) in
            positions.iter_mut().zip(&mut texcoords).zip(vertex_indices)
        {
            let at = vertex
                .checked_mul(vertex_stride)
                .and_then(|bytes| bytes.checked_add(vertex_offset))
                .ok_or(GraphicsError::IndexOutOfRange)?;
            let mut raw = [0u8; 32];
            Self::read_resource(vertex_res, memory, at, &mut raw)?;
            for (value, bytes) in position
                .iter_mut()
                .chain(texcoord.iter_mut())
                .zip(raw.as_chunks::<4>().0)
            {
                *value = f32::from_le_bytes(*bytes);
            }
        }

        Ok((positions, texcoords))
    }

    /// Resolve the SRV and sampler tables, fetch one textured triangle and
    /// draw it on the custom RDNA2->Metal pipeline, textured backend, or
    /// software reference. Every check runs before any drawing.
    #[allow(clippy::too_many_arguments)]
    fn textured_draw_with_pipeline(
        &self,
        memory: &GuestMemory,
        bindings: &TableBindings,
        root_signature: &RootSignature,
        (vertex_resource, vertex_offset, vertex_stride): (Option<GraphicsHandle>, usize, usize),
        vertex_indices: [usize; 3],
        (viewport, clear_color): ((usize, usize), [u8; 4]),
        (renderer, backend_id): (Option<&TexturedBackendRenderer<'_>>, GraphicsBackendId),
        custom_msl: Option<(&str, &Rdna2PipelineRenderer)>,
    ) -> Result<(Vec<u8>, Vec<bool>), GraphicsError> {
        let srv_req = root_signature.srv.ok_or(GraphicsError::InvalidDescriptor)?;
        let sampler_req = root_signature
            .sampler
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let srv = self.resolve_binding(bindings, srv_req, bindings.srv_heap)?;
        let sampler = self.resolve_binding(bindings, sampler_req, bindings.sampler_heap)?;
        let Descriptor::Sampler(mut sampler) = sampler else {
            return Err(GraphicsError::InvalidDescriptor);
        };
        let (format, width, height, bytes, content_hash, mip_levels, mip_level) = match srv {
            Descriptor::NullSrv { dimension, format } => {
                // A null view reads zero, but only under a compatible access
                // contract. Revalidate here so a direct call path cannot feed a
                // mismatched view into the 2D float sampler.
                if !dimension.supports_texture2d_sample() || !float_sample_compatible_format(format)
                {
                    return Err(GraphicsError::Unsupported(
                        "null SRV is incompatible with the 2D float sample pipeline",
                    ));
                }
                sampler.border_color = [0.0; 4];
                (TextureFormat::Rgba8Unorm, 1, 1, vec![0; 4], None, 1, 0)
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 87,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                let (f, w, h, b) =
                    self.phoenix_v370_sample_bgra(resource, root_signature.device, memory)?;
                (f, w, h, b, None, 1, 0)
            }
            Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 65,
            } => {
                if self.backend_id != GraphicsBackendId::MetalNative {
                    return Err(GraphicsError::NativeMetalRequired);
                }
                let (f, w, h, b) =
                    self.phoenix_v369_sample_alpha(resource, root_signature.device, memory)?;
                (f, w, h, b, None, 1, 0)
            }
            Descriptor::Srv {
                resource,
                format,
                level,
            } => {
                // Placed/msaa-registry resources have no entry in the
                // ordinary resource store; like the PhoenixV17MsaaSrv arms
                // above, they skip the ordinary state check (lifetime is
                // proven by registry presence + read_sampled_texture_level).
                let state = if self.phoenix_v16_msaa.contains_key(&resource) {
                    ResourceStates::COMMON.0
                } else {
                    self.resources
                        .get(&resource)
                        .ok_or(GraphicsError::InvalidResourceHandle)?
                        .state
                        .0
                };
                if state != ResourceStates::COMMON.0
                    && (state & ResourceStates::PIXEL_SHADER_RESOURCE.0 == 0
                        || state & !READ_STATES != 0)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let mip_levels = if let Some(entry) = self.phoenix_v16_msaa.get(&resource) {
                    entry.desc.mip_levels.saturating_sub(level).max(1)
                } else {
                    u32::from(
                        self.resources
                            .get(&resource)
                            .ok_or(GraphicsError::InvalidResourceHandle)?
                            .desc
                            .mip_levels,
                    )
                    .saturating_sub(level)
                    .max(1)
                };
                let (format, width, height, bytes, content_hash) =
                    self.read_sampled_texture_level_with_hash(resource, memory, format, level)?;
                (
                    format,
                    width,
                    height,
                    bytes,
                    content_hash,
                    mip_levels,
                    level,
                )
            }
            Descriptor::SparseTextureSrv {
                _address: address,
                _bytes: bytes_len,
                _format: tex_format,
                _dimension: dimension,
                _width: width,
                _height: height,
            } => {
                let (format, width, height, bytes) = Self::read_sparse_texture_srv_level(
                    memory, address, bytes_len, tex_format, dimension, width, height,
                )?;
                (format, width, height, bytes, None, 1, 0)
            }
            _ => return Err(GraphicsError::InvalidDescriptor),
        };

        let (positions, texcoords) = self.fetch_textured_vertices(
            memory,
            (vertex_resource, vertex_offset, vertex_stride),
            vertex_indices,
        )?;
        let coverage = Self::triangle_coverage(&positions, viewport)?;
        let tex_view = TextureView {
            format,
            width,
            height,
            bytes: &bytes,
            mip_levels,
            mip_level,
            content_hash,
        };
        let draw = TexturedDraw {
            positions,
            texcoords,
            viewport,
            clear_color,
            texture: tex_view,
            sampler,
        };
        let pixels = if let Some((msl, r)) = custom_msl {
            r(&Rdna2Draw {
                msl,
                positions,
                texcoords: Some(texcoords),
                viewport,
                clear_color,
                texture: Some(TextureView {
                    format,
                    width,
                    height,
                    bytes: &bytes,
                    mip_levels,
                    mip_level,
                    content_hash,
                }),
                sampler: Some(sampler),
            })
        } else if let Some(renderer) = renderer {
            renderer(&draw)
        } else if backend_id == GraphicsBackendId::MetalNative {
            return Err(GraphicsError::NativeMetalRequired);
        } else {
            Self::execute_software_reference_textured_draw(&draw)
        }?;
        Ok((pixels, coverage))
    }

    /// Validate that every descriptor in a table range lies inside the heap
    /// whose base slot is `base_index`. APPEND is resolved in declaration
    /// order, matching the creation-time layout validation.
    fn validate_table_capacity(
        ranges: &[Rts0Range],
        base_index: usize,
        heap_len: usize,
    ) -> Result<(), GraphicsError> {
        let mut cursor = 0u32;
        for range in ranges {
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            let end = start
                .checked_add(range.count)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let heap_end = base_index
                .checked_add(end as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            if heap_end > heap_len {
                return Err(GraphicsError::InvalidDescriptor);
            }
            cursor = end;
        }
        Ok(())
    }

    /// The descriptor or static sampler that the binding for the current
    /// shader input names, whatever its root-signature origin.
    fn resolve_binding(
        &self,
        bindings: &TableBindings,
        required: RequiredBinding,
        bound_heap: Option<u32>,
    ) -> Result<Descriptor, GraphicsError> {
        let (parameter, descriptor_offset) = match required {
            RequiredBinding::Table {
                parameter,
                descriptor_offset,
            } => (parameter, descriptor_offset),
            RequiredBinding::StaticSampler { index } => {
                let (_, layout) = bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let record = layout
                    .model
                    .static_samplers
                    .get(index)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                return Ok(Descriptor::Sampler(phoenix_v46_static_sampler(record)?));
            }
            RequiredBinding::RootDescriptor { parameter } => {
                // CBV/SRV/UAV root descriptors carry a GPU virtual address,
                // not a descriptor. A sampler has no root-descriptor form.
                let address = *bindings
                    .root_srvs
                    .get(&parameter)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let (_, layout) = bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let (resource, offset) = self.translate_gpu_address(layout.device, address, 4)?;
                if offset != 0 {
                    return Err(GraphicsError::Unsupported(
                        "root SRV texture with a nonzero resource offset",
                    ));
                }
                let res = self
                    .resources
                    .get(&resource)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if res.device != layout.device || res.desc.dimension != ResourceDimension::Texture2D
                {
                    return Err(GraphicsError::Unsupported(
                        "root SRV is not a texture of the bound device",
                    ));
                }
                let format = res
                    .texture_format
                    .or(if res.desc.format_rgba8 {
                        Some(TextureFormat::Rgba8Unorm)
                    } else {
                        None
                    })
                    .ok_or(GraphicsError::Unsupported("root SRV texture format"))?;
                return Ok(Descriptor::Srv {
                    resource,
                    format,
                    level: 0,
                });
            }
        };
        let base = bindings.tables[parameter].ok_or(GraphicsError::InvalidDescriptor)?;
        let recorded_revision =
            bindings.table_revisions[parameter].ok_or(GraphicsError::InvalidDescriptor)?;
        let handle = base
            .offset(descriptor_offset)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let (heap_handle, index) = self
            .decode_gpu_descriptor_handle(handle.0)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        let heap_id = heap_handle.id;
        let index = index as usize;
        // None = the table base is authoritative (console-form binds whose
        // heap differs from the currently set descriptor heap; observed
        // live on this title, where the splash table lives in a heap other
        // than the bound CBV/SRV heap). Some(id) keeps the strict check.
        if let Some(bound) = bound_heap {
            if bound != heap_id {
                return Err(GraphicsError::InvalidDescriptor);
            }
        }
        let heap = self
            .descriptor_heaps
            .get(&heap_id)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        // A guest may rewrite or copy the slot after recording the table.
        // Execution always reads the live slot, so the descriptor the draw
        // observes is the current one. The recorded revision is checked here
        // to make that invalidation explicit: no resolved host binding from a
        // previous revision is reused. Plain guest stores to the heap
        // (no device call) are folded into the live slot and revision
        // before resolution by `remirror_bound_descriptor_tables`
        // (submit_sync), which runs at every draw/dispatch bind from
        // `phoenix_v36_apply_command`; a revision mismatch reaching here
        // therefore means a device-side rewrite after that re-mirror,
        // and the live slot read below still observes it.
        if heap.revision != recorded_revision {
            debug_assert!(heap.revision > recorded_revision);
        }
        let d = heap
            .slots
            .get(index)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if self.backend_id == GraphicsBackendId::MetalNative && console_samplers_enabled() {
            if let Descriptor::ConsoleSampler { _words, .. } = &d {
                return Ok(Descriptor::Sampler(phoenix_v368_sampler(_words)?));
            }
        }
        Ok(d)
    }

    /// Software reference for a textured triangle: the coverage rule of
    /// [`Self::execute_software_reference_draw`], affine interpolation of the
    /// texture coordinate at each pixel center, and point sampling with the
    /// sampler address mode. The texel index is `floor(coord * size)` and the
    /// D3D12 address mode is applied to it in texel space: wrap is
    /// `index rem_euclid(size)`, mirror is `index rem_euclid(2 * size)`
    /// reflected around the far edge, and clamp is
    /// `index.clamp(0, size - 1)`. Mirror-once is the absolute value of the
    /// coordinate, so the texel index is `floor(|coord| * size)`, clamped to
    /// the texture. Border reads the border colour instead of a texel when
    /// the index is outside the texture.
    /// BC1 levels are decoded with `xenora_texture::decode_bc1`. Positions
    /// must have `w == 1`.
    pub fn execute_software_reference_textured_draw(
        draw: &TexturedDraw<'_>,
    ) -> Result<Vec<u8>, GraphicsError> {
        draw.sampler.validate()?;
        if draw.positions.iter().any(|position| position[3] != 1.0) {
            return Err(GraphicsError::Unsupported(
                "software textured draw with w other than 1",
            ));
        }
        if draw
            .positions
            .iter()
            .chain(&draw.texcoords)
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let max = MAX_TEXTURE_DIMENSION;
        if !(1..=max).contains(&draw.texture.width) || !(1..=max).contains(&draw.texture.height) {
            return Err(GraphicsError::Unsupported("texture size"));
        }
        let texels = decode_texture(&draw.texture)?;
        let (tex_w, tex_h) = (draw.texture.width as usize, draw.texture.height as usize);
        let (w, h) = draw.viewport;
        let count = w
            .checked_mul(h)
            .filter(|&count| (1..=MAX_SOFTWARE_TEXTURED_PIXELS).contains(&count))
            .ok_or(GraphicsError::InvalidViewport)?;
        let mut pixels = draw.clear_color.repeat(count);
        let window = |p: [f32; 4]| [(p[0] + 1.0) * 0.5 * w as f32, (1.0 - p[1]) * 0.5 * h as f32];
        let [p0, p1, p2] = draw.positions.map(window);
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };
        let area = edge(p0, p1, p2);
        if area.abs() < 1e-5 {
            return Ok(pixels);
        }
        // `None` means the sample reads the border colour rather than a texel.
        let nearest = |coord: f32, size: usize, mode: u32| -> Option<usize> {
            let scaled = (f64::from(coord) * size as f64)
                .clamp(-MAX_SAFE_TEXTURE_COORD, MAX_SAFE_TEXTURE_COORD);
            let index = scaled.floor() as i64;
            let extent = size as i64;
            let texel = match mode {
                D3D12_TEXTURE_ADDRESS_MODE_WRAP => index.rem_euclid(extent),
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR => {
                    let mirrored = index.rem_euclid(2 * extent);
                    if mirrored < extent {
                        mirrored
                    } else {
                        2 * extent - 1 - mirrored
                    }
                }
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => {
                    // The coordinate is mirrored once about zero, so the
                    // absolute value of the scaled coordinate picks the
                    // texel before the clamp.
                    scaled.abs().floor().clamp(0.0, (extent - 1) as f64) as i64
                }
                D3D12_TEXTURE_ADDRESS_MODE_BORDER => {
                    // A texel index outside the texture reads the border
                    // colour, on this axis and on any other border axis.
                    if !(0..extent).contains(&index) {
                        return None;
                    }
                    index
                }
                // The sampler was validated, so this is the clamp mode.
                _ => index.clamp(0, extent - 1),
            };
            Some(texel as usize)
        };
        let border = draw
            .sampler
            .border_color
            .map(|value| (value * 255.0).round() as u8);
        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let b = [edge(p1, p2, pt), edge(p2, p0, pt), edge(p0, p1, pt)];
                let inside = if area > 0.0 {
                    b.iter().all(|&e| e >= 0.0)
                } else {
                    b.iter().all(|&e| e <= 0.0)
                };
                if !inside {
                    continue;
                }
                let [u, v] = [0, 1].map(|axis| {
                    (0..3)
                        .map(|k| b[k] / area * draw.texcoords[k][axis])
                        .sum::<f32>()
                });
                let idx = (y * w + x) * 4;
                match (
                    nearest(u, tex_w, draw.sampler.address_u),
                    nearest(v, tex_h, draw.sampler.address_v),
                ) {
                    (Some(u_texel), Some(v_texel)) => {
                        let texel = (v_texel * tex_w + u_texel) * 4;
                        pixels[idx..idx + 4].copy_from_slice(&texels[texel..texel + 4]);
                    }
                    // A border axis outside the texture reads the border
                    // colour, whichever axis it is.
                    _ => pixels[idx..idx + 4].copy_from_slice(&border),
                }
            }
        }
        Ok(pixels)
    }

    /// Read `out.len()` bytes at `offset` of a resource, from its guest backing
    /// when it has one. The range must lie inside the resource's size.
    fn read_resource(
        res: &GraphicsResource,
        memory: &GuestMemory,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), GraphicsError> {
        Self::read_resource_with_backing(res, memory, offset, out, res.guest_backing_addr)
    }

    /// As `read_resource`, but the caller supplies the effective backing:
    /// the resource's bound guest address, or a proven whole-resource
    /// mapping resolved at the sampled-read site. `None` copies the shadow.
    fn read_resource_with_backing(
        res: &GraphicsResource,
        memory: &GuestMemory,
        offset: usize,
        out: &mut [u8],
        backing: Option<u64>,
    ) -> Result<(), GraphicsError> {
        // Capacity is `shadow_len`: a bind-dropped shadow has empty
        // `data` but the full span is guest-readable via `backing`.
        let capacity = (res.data.len() as u64).max(res.shadow_len);
        let end = offset
            .checked_add(out.len())
            .filter(|&end| end as u64 <= capacity)
            .ok_or(GraphicsError::IndexOutOfRange)?;
        match backing {
            Some(guest_addr) => {
                let address = guest_addr
                    .checked_add(offset as u64)
                    .filter(|address| address.checked_add(out.len() as u64).is_some())
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                memory.read_bytes(address, out)?;
            }
            None => {
                if end > res.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                out.copy_from_slice(&res.data[offset..end]);
            }
        }
        Ok(())
    }

    /// Pixel centres covered by one triangle under the Direct3D 11.3
    /// rasterisation rules, including the top-left fill rule. Draw
    /// composition uses this mask so a backend image contributes only its
    /// triangle pixels to a persistent framebuffer.
    fn triangle_coverage(
        vertices: &[[f32; 4]; 3],
        viewport: (usize, usize),
    ) -> Result<Vec<bool>, GraphicsError> {
        let (w, h) = viewport;
        let count = w.checked_mul(h).ok_or(GraphicsError::InvalidViewport)?;
        if vertices.iter().flatten().any(|value| !value.is_finite()) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let window = |p: [f32; 4]| [(p[0] + 1.0) * 0.5 * w as f32, (1.0 - p[1]) * 0.5 * h as f32];
        let [p0, p1, p2] = vertices.map(window);
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };
        let area = edge(p0, p1, p2);
        let mut coverage = vec![false; count];
        if area.abs() < 1e-5 {
            return Ok(coverage);
        }
        // Direct3D 11.3 top-left fill rule (#1777): a pixel centre that lies
        // exactly on an edge is covered only when that edge is a top edge
        // (exactly horizontal, with the rest of the triangle below it) or a
        // left edge (with the triangle interior to its right). The rule does
        // not depend on the winding, so the winding is normalised first and
        // every edge is then classified from its direction.
        let mut triangle = [p0, p1, p2];
        if area < 0.0 {
            triangle.swap(1, 2);
        }
        let [t0, t1, t2] = triangle;
        // Each directed edge runs the same way round the normalised
        // triangle, so the interior lies to its right and the edge functions
        // below are positive inside the triangle for every pixel centre.
        let top_or_left = [(t1, t2, t0), (t2, t0, t1), (t0, t1, t2)].map(|(a, b, c)| {
            if a[1] == b[1] {
                // Horizontal: a top edge when the triangle lies below it.
                c[1] > a[1]
            } else {
                // The interior is to the right of the edge, so an edge that
                // runs downwards is a left edge.
                b[1] > a[1]
            }
        });
        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let b = [edge(t1, t2, pt), edge(t2, t0, pt), edge(t0, t1, pt)];
                coverage[y * w + x] = b
                    .iter()
                    .zip(top_or_left)
                    .all(|(&value, keep)| value > 0.0 || (value == 0.0 && keep));
            }
        }
        Ok(coverage)
    }

    /// Software reference rasterizer for deterministic test verification when GPU tests are off.
    pub fn execute_software_reference_draw(
        vertices: &[[f32; 4]; 3],
        viewport: (usize, usize),
        clear_color: [u8; 4],
    ) -> Result<Vec<u8>, GraphicsError> {
        let (w, h) = viewport;
        let mut pixels = clear_color.repeat(w * h);

        // Convert clip-space coordinates to window pixels [0, w-1] x [0, h-1]
        let p0 = [
            (vertices[0][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[0][1]) * 0.5 * h as f32,
        ];
        let p1 = [
            (vertices[1][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[1][1]) * 0.5 * h as f32,
        ];
        let p2 = [
            (vertices[2][0] + 1.0) * 0.5 * w as f32,
            (1.0 - vertices[2][1]) * 0.5 * h as f32,
        ];

        // 2D barycentric edge functions
        let edge = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| -> f32 {
            (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
        };

        let area = edge(p0, p1, p2);
        if area.abs() < 1e-5 {
            return Ok(pixels);
        }

        for y in 0..h {
            for x in 0..w {
                let pt = [x as f32 + 0.5, y as f32 + 0.5];
                let w0 = edge(p1, p2, pt);
                let w1 = edge(p2, p0, pt);
                let w2 = edge(p0, p1, pt);

                let inside = if area > 0.0 {
                    w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0
                } else {
                    w0 <= 0.0 && w1 <= 0.0 && w2 <= 0.0
                };

                if inside {
                    let idx = (y * w + x) * 4;
                    pixels[idx..idx + 4].copy_from_slice(&[255, 0, 0, 255]);
                }
            }
        }

        Ok(pixels)
    }
}

#[cfg(test)]
mod proven_guest_backing_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    fn rgba8_texture(g: &mut GraphicsContext) -> (GraphicsHandle, GraphicsHandle) {
        let device = g.create_device().unwrap();
        let desc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: 2,
            height: 2,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: true,
        };
        let h = g
            .create_committed_resource(device, desc, ResourceStates::COMMON, None)
            .unwrap();
        (device, h)
    }

    #[test]
    fn proven_binder_rejects_unaligned_rebind_and_render_produced() {
        let mut g = GraphicsContext::new();
        let (_device, h) = rgba8_texture(&mut g);
        assert!(g.bind_proven_guest_backing(h, 0x10004, 4096).is_err());
        g.bind_proven_guest_backing(h, 0x10000, 4096).unwrap();
        assert_eq!(g.resources[&h].guest_backing_addr, Some(0x10000));
        // Already bound: a second proof and the CLXVI wrapper both fail.
        assert!(g.bind_proven_guest_backing(h, 0x20000, 4096).is_err());
        assert!(g.clxvi_bind_guest_backing(h, 0x30000).is_err());

        let (_d2, rendered) = rgba8_texture(&mut g);
        g.resources.get_mut(&rendered).unwrap().rendered_epoch = 1;
        assert!(
            g.bind_proven_guest_backing(rendered, 0x40000, 4096)
                .is_err()
        );
        assert_eq!(g.resources[&rendered].guest_backing_addr, None);
    }

    #[test]
    fn proven_binder_rejects_aliasing_span() {
        let mut g = GraphicsContext::new();
        let (_device, a) = rgba8_texture(&mut g);
        let (_d, b) = rgba8_texture(&mut g);
        g.bind_proven_guest_backing(a, 0x10000, 4096).unwrap();
        // `b` is 16 bytes; a 16-byte-aligned span at 0x10008 overlaps `a`.
        assert!(g.bind_proven_guest_backing(b, 0x10008, 16).is_err());
        assert_eq!(g.resources[&b].guest_backing_addr, None);
    }

    #[test]
    fn mapped_committed_texture_live_reads_until_render_produced() {
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        assert_eq!(g.proven_mapped_guest_backing(h), Some(0x80000));

        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        m.write_bytes(0x80000, &frame1).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame1
        );
        // A CPU rewrite (the next movie plane) is observed at the next read.
        let frame2 = [16u8, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        m.write_bytes(0x80000, &frame2).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );

        // Once GPU work has produced the contents, the shadow wins again:
        // the resource is render-produced and must not live-read.
        g.resources
            .get_mut(&h)
            .unwrap()
            .data
            .copy_from_slice(&[9u8; 16]);
        g.resources.get_mut(&h).unwrap().rendered_epoch = 1;
        assert_eq!(g.proven_mapped_guest_backing(h), None);
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            vec![9u8; 16]
        );
    }

    #[test]
    fn partial_mapping_is_not_proven() {
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        g.reserve_gpu_address(device, 0x80000, 4).unwrap();
        g.map_gpu_address(device, 0x80000, 4, h, 0).unwrap();
        assert_eq!(g.proven_mapped_guest_backing(h), None);
    }

    #[test]
    fn sampled_content_hash_matches_runner_vectors() {
        // Expected values derived independently of both implementations
        // (a Python replication of the runner algorithm in
        // crates/cli/src/runner_graphics.rs), pinning this loader copy to
        // the runner's cache-key hash. Re-derived when the seeds changed:
        // the previous literals matched neither current copy, while the
        // loader and runner implementations remain seed-identical.
        assert_eq!(
            GraphicsContext::sampled_texture_content_hash(&[]),
            (0xa5ac_2959_6e81_9dde, 0x7474_3a91_7052_bf81)
        );
        assert_eq!(
            GraphicsContext::sampled_texture_content_hash(b"a"),
            (0x6721_df21_51bd_e36d, 0xce84_e142_7673_cd57)
        );
        assert_eq!(
            GraphicsContext::sampled_texture_content_hash(&[
                1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16
            ]),
            (0x2ff3_7b6e_3915_b26a, 0xc84f_10af_a005_4bf2)
        );
    }

    #[test]
    fn sampled_hash_chunked_update_matches_one_shot() {
        // The copy+hash fusion feeds the seeded state in 64 KiB
        // chunks (the production chunk size); the result must be
        // byte-identical to the one-shot walk for every shape,
        // including the empty buffer, sub-word tails, and lengths
        // straddling chunk boundaries. Patterned bytes are a
        // deterministic re-derivation, not the production buffers.
        const CHUNK: usize = 64 * 1024;
        for len in [
            0usize,
            1,
            7,
            8,
            9,
            63,
            64,
            65,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            CHUNK + 7,
            2 * CHUNK + 13,
            200_001,
        ] {
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut state = GraphicsContext::sampled_hash_seed(len);
            let chunk_count = len.div_ceil(CHUNK);
            for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
                state =
                    GraphicsContext::sampled_hash_update(state, chunk, index + 1 == chunk_count);
            }
            assert_eq!(
                GraphicsContext::sampled_hash_finish(state),
                GraphicsContext::sampled_texture_content_hash(&bytes),
                "len={len}"
            );
        }
    }

    #[test]
    fn hashed_sampled_read_matches_legacy_bytes_and_hash() {
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();

        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        m.write_bytes(0x80000, &frame1).unwrap();

        let ((format, w, hgt, bytes), hash) = g
            .read_sampled_texture_level_hashed(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!((format, w, hgt), (TextureFormat::Rgba8Unorm, 2, 2));
        assert_eq!(bytes.as_slice(), &frame1);
        assert_eq!(hash, (0x2ff3_7b6e_3915_b26a, 0xc84f_10af_a005_4bf2));
        // The legacy wrapper observes the same live guest bytes.
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame1
        );
    }

    #[test]
    fn with_hash_populates_film_hash_and_legacy_repeat_has_none() {
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        m.write_bytes(0x80000, &frame1).unwrap();

        // Film-classified (single mip, proven backing): every read is
        // hashed, and the hash threaded out is the content hash of
        // the returned bytes — the value `TextureView::content_hash`
        // carries to backends.
        assert!(g.sampled_texture_is_film(h));
        let (_, _, _, bytes, hash) = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(bytes.as_slice(), &frame1);
        assert_eq!(
            hash,
            Some(GraphicsContext::sampled_texture_content_hash(&frame1))
        );
        // A second film read in the same frame still hashes.
        let (_, _, _, _, hash2) = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(hash2, hash);

        // Non-film (two mips): the first read per frame hashes, a
        // same-frame repeat takes the legacy path and reports `None`.
        g.resources.get_mut(&h).unwrap().desc.mip_levels = 2;
        g.present_sequence = 1;
        let (_, _, _, _, first) = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(first, hash);
        let (_, _, _, bytes3, repeat) = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(bytes3.as_slice(), &frame1);
        assert_eq!(repeat, None);
    }

    #[test]
    fn sampled_hash_check_at_use_records_doubt_and_preserves_live_read() {
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        // Two levels keep this texture out of the film class (see
        // `sampled_texture_is_film`), so the once-per-frame cadence this
        // test pins still applies to it; film reads hash on every read.
        g.resources.get_mut(&h).unwrap().desc.mip_levels = 2;
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let frame2 = [16u8, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        m.write_bytes(0x80000, &frame1).unwrap();

        // Per-key state assertions (the mismatch counter is process-wide
        // and other parallel tests may advance it; this resource's
        // stored hash/doubt are the precise expectations).
        let key = (g.sampled_registry_context(), h.to_u64(), 0);
        let hash1 = GraphicsContext::sampled_texture_content_hash(&frame1);
        let hash2 = GraphicsContext::sampled_texture_content_hash(&frame2);
        let state_of = || {
            let registry = TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = &registry.states[&key];
            (state.last_hash, state.doubt_until_frame)
        };
        let checks_before = sampled_hash_check_count();

        // First read in frame 0: first sight stores frame1's hash, no doubt.
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame1
        );
        assert_eq!(state_of(), (Some(hash1), 0));

        // Guest rewrites the backing (the Bink shape) in the same frame:
        // the read still returns the live new bytes, but the at-use
        // check runs at most once per frame per resource, so the stored
        // hash (and the absence of a doubt) is unchanged.
        m.write_bytes(0x80000, &frame2).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );
        assert_eq!(state_of(), (Some(hash1), 0));

        // Next present frame: the change is caught at use — the stored
        // hash now stands for the new bytes and the doubt runs 120
        // frames past the checking frame. Bytes returned are still the
        // live guest bytes (diagnostics never rewrite the read), and
        // the process-wide counters advanced.
        g.present_sequence = 1;
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );
        assert_eq!(state_of(), (Some(hash2), 1 + TEX_HASH_DOUBT_FRAMES),);
        assert!(sampled_hash_mismatch_count() > 0);
        assert!(sampled_hash_check_count() > checks_before);

        // Unchanged bytes next frame match again (the stored hash now
        // stands for the new bytes): no new doubt is opened.
        g.present_sequence = 2;
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );
        assert_eq!(state_of(), (Some(hash2), 1 + TEX_HASH_DOUBT_FRAMES),);
    }

    #[test]
    fn hash_registry_keys_per_level_not_per_resource() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let desc = ResourceDesc {
            dimension: ResourceDimension::Texture2D,
            width: 2,
            height: 2,
            depth_or_array_size: 1,
            mip_levels: 2,
            format_rgba8: true,
        };
        let h = g
            .create_committed_resource(device, desc, ResourceStates::COMMON, None)
            .unwrap();
        // Two levels of a 2x2 RGBA8 texture: 16 bytes at level 0, 4 at level 1.
        let len = g.resources[&h].shadow_len;
        assert_eq!(len, 20);
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x80000, &[1u8; 16]).unwrap();
        m.write_bytes(0x80010, &[2u8; 4]).unwrap();

        let context = g.sampled_registry_context();
        let key = |level: u32| (context, h.to_u64(), level);
        let observed = |level: u32| {
            TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .states[&key(level)]
                .observed_writes
        };

        // A later frame forces both reads through the hashed path. Keyed by
        // resource alone, level 1 would be compared against level 0's hash
        // and report a false write; keyed per level each is a first sight.
        g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        g.present_sequence = 1;
        g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 1)
            .unwrap();
        assert_eq!(observed(0), 0);
        assert_eq!(observed(1), 0);

        let key0_before = g.sampled_texture_freshness_key(h, 0).unwrap();
        let key1_before = g.sampled_texture_freshness_key(h, 1).unwrap();
        // Rewrite only level 1's bytes and sample it in the next frame.
        m.write_bytes(0x80010, &[3u8; 4]).unwrap();
        g.present_sequence = 2;
        g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 1)
            .unwrap();
        assert_eq!(observed(0), 0);
        assert_eq!(observed(1), 1);
        assert_eq!(g.sampled_texture_freshness_key(h, 0), Some(key0_before));
        assert_ne!(g.sampled_texture_freshness_key(h, 1), Some(key1_before));
    }

    #[test]
    fn epoch_bump_forces_same_frame_hash_recheck_on_mapped_plane() {
        // Non-film (two mips) mapped plane: a plain same-frame rewrite
        // does not rehash (pinned by
        // `sampled_hash_check_at_use_records_doubt_and_preserves_live_read`),
        // but a guest-write epoch bump — the Bink writeback signal —
        // invalidates the stored hash entry in the same frame.
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        g.resources.get_mut(&h).unwrap().desc.mip_levels = 2;
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let frame2 = [16u8, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        m.write_bytes(0x80000, &frame1).unwrap();

        let key = (g.sampled_registry_context(), h.to_u64(), 0);
        let stored = || {
            let registry = TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = &registry.states[&key];
            (state.last_hash, state.last_epoch)
        };
        let hash1 = GraphicsContext::sampled_texture_content_hash(&frame1);
        let hash2 = GraphicsContext::sampled_texture_content_hash(&frame2);

        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame1
        );
        assert_eq!(stored(), (Some(hash1), Some(0)));
        let freshness_before = g.sampled_texture_freshness_key(h, 0).unwrap();

        // Guest rewrites the plane and the writeback lands as an epoch
        // bump: the freshness key changes and the very next read in
        // the same present frame rehashes (stored entry invalidated).
        m.write_bytes(0x80000, &frame2).unwrap();
        assert_eq!(g.note_guest_write(0x80000, 1), vec![h]);
        assert_ne!(
            g.sampled_texture_freshness_key(h, 0),
            Some(freshness_before)
        );
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );
        assert_eq!(stored(), (Some(hash2), Some(1)));
    }

    #[test]
    fn film_classification_and_every_read_hash() {
        // Classification: linear (no swizzle entry, or SwizzleMode::Linear)
        // single-mip Texture2D is film; a tiled mode or a second mip is not.
        let mut g = GraphicsContext::new();
        let (device, h) = rgba8_texture(&mut g);
        assert!(g.sampled_texture_is_film(h));
        g.swizzle_modes
            .insert(h, xenora_texture::SwizzleMode::Linear);
        assert!(g.sampled_texture_is_film(h));
        g.swizzle_modes
            .insert(h, xenora_texture::SwizzleMode::Micro256BS);
        assert!(!g.sampled_texture_is_film(h));
        g.swizzle_modes.remove(&h);
        g.resources.get_mut(&h).unwrap().desc.mip_levels = 2;
        assert!(!g.sampled_texture_is_film(h));
        g.resources.get_mut(&h).unwrap().desc.mip_levels = 1;

        // Every-read guarantee: a same-frame guest rewrite is hashed and
        // stored at the very next film read, unlike the once-per-frame
        // cadence pinned by the non-film test above, and each completed
        // film read advances the counter.
        let len = g.resources[&h].data.len() as u64;
        g.reserve_gpu_address(device, 0x80000, len).unwrap();
        g.map_gpu_address(device, 0x80000, len, h, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x80000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let frame1 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let frame2 = [16u8, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        m.write_bytes(0x80000, &frame1).unwrap();
        let key = (g.sampled_registry_context(), h.to_u64(), 0);
        let hash2 = GraphicsContext::sampled_texture_content_hash(&frame2);
        let film_before = GraphicsContext::sampled_film_read_count();

        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame1
        );
        m.write_bytes(0x80000, &frame2).unwrap();
        assert_eq!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
                .unwrap()
                .3,
            frame2
        );
        // Same present frame, already rehashed and stored (doubt opened).
        let stored = TEX_HASH_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .states[&key]
            .last_hash;
        assert_eq!(stored, Some(hash2));
        // Counter is process-wide and parallel tests may add; it can only
        // have advanced by at least this test's two film reads.
        assert!(GraphicsContext::sampled_film_read_count() >= film_before + 2);
    }

    #[test]
    fn tiled_atlas_borrows_shadow_but_keeps_independent_sample_snapshots() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let memory = GuestMemory::new();
        let h = g
            .create_committed_standard_texture2d(
                device,
                2,
                2,
                xenora_texture::SwizzleMode::Block4KBS,
                &[3; 4096],
            )
            .unwrap();
        let texture = &g.resources[&h];
        let output = vec![7; 16];
        let ptr = output.as_ptr();
        let result = GraphicsContext::detile_resource(texture, &memory, None, 4096, |input| {
            assert_eq!(input.as_ptr(), texture.data.as_ptr());
            Ok(output)
        })
        .unwrap();
        assert_eq!(result.as_ptr(), ptr);

        let format = TextureFormat::Rgba8Unorm;
        let (first, before) = g
            .read_sampled_texture_level_hashed(h, &memory, format, 0)
            .unwrap();
        g.resources.get_mut(&h).unwrap().data.fill(9);
        let (second, after) = g
            .read_sampled_texture_level_hashed(h, &memory, format, 0)
            .unwrap();
        assert_eq!(first.3, [3; 16]);
        assert_eq!(second.3, [9; 16]);
        assert_ne!(before, after);
    }

    #[test]
    fn guest_backed_tiled_plane_is_film_and_rehashes_every_read() {
        // The Bink shape in Xenora: a borrowed-standard texture is
        // Block4KBS-tiled and guest-backed, so the swizzle-only test used
        // to miss it. A guest rewrite must be rehashed and stored at the
        // very next read, in the same present frame.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x40000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        let h = g
            .create_borrowed_standard_texture(device, &m, 0x40000, 2, 2, TextureFormat::Rgba8Unorm)
            .unwrap();
        assert_eq!(g.swizzle_modes[&h], xenora_texture::SwizzleMode::Block4KBS);
        assert!(g.resources[&h].guest_backing_addr.is_some());
        assert!(g.sampled_texture_is_film(h));

        let key = (g.sampled_registry_context(), h.to_u64(), 0);
        let stored = || {
            TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .states[&key]
                .last_hash
        };
        let film_before = GraphicsContext::sampled_film_read_count();

        let first = g
            .read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap()
            .3;
        assert_eq!(first, vec![0u8; 16]);
        assert_eq!(
            stored(),
            Some(GraphicsContext::sampled_texture_content_hash(&first))
        );

        // Guest rewrites the whole tiled plane in the same frame; the
        // next film read detiles the live bytes and stores their hash
        // immediately (uniform tiled bytes detile to uniform linear).
        m.write_bytes(0x40000, &[0xAAu8; 4096]).unwrap();
        let second = g
            .read_sampled_texture_level(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap()
            .3;
        assert_eq!(second, vec![0xAAu8; 16]);
        assert_eq!(first, [0; 16]);
        assert_eq!(
            stored(),
            Some(GraphicsContext::sampled_texture_content_hash(&second))
        );
        assert!(GraphicsContext::sampled_film_read_count() >= film_before + 2);
    }

    #[test]
    fn movie_plane_shape_is_one_mip_of_one_or_two_byte_texels() {
        let desc = |dimension, mip_levels, array_size| ResourceDesc {
            dimension,
            width: 4,
            height: 4,
            depth_or_array_size: array_size,
            mip_levels,
            format_rgba8: false,
        };
        let shape = GraphicsContext::movie_plane_shape;
        assert!(shape(
            &desc(ResourceDimension::Texture2D, 1, 1),
            Some(TextureFormat::R8Unorm)
        ));
        assert!(shape(
            &desc(ResourceDimension::Texture2D, 1, 1),
            Some(TextureFormat::R16Unorm)
        ));
        assert!(shape(
            &desc(ResourceDimension::Texture2D, 1, 1),
            Some(TextureFormat::Rg8Unorm)
        ));
        // Four bytes a texel, blocks, a mip chain, an array or no format is
        // not the movie-plane guess.
        assert!(!shape(
            &desc(ResourceDimension::Texture2D, 1, 1),
            Some(TextureFormat::Rgba8Unorm)
        ));
        assert!(!shape(
            &desc(ResourceDimension::Texture2D, 1, 1),
            Some(TextureFormat::Bc1Unorm)
        ));
        assert!(!shape(
            &desc(ResourceDimension::Texture2D, 2, 1),
            Some(TextureFormat::R8Unorm)
        ));
        assert!(!shape(
            &desc(ResourceDimension::Texture2D, 1, 2),
            Some(TextureFormat::R8Unorm)
        ));
        assert!(!shape(
            &desc(ResourceDimension::Texture3D, 1, 1),
            Some(TextureFormat::R8Unorm)
        ));
        assert!(!shape(&desc(ResourceDimension::Texture2D, 1, 1), None));
    }

    #[test]
    fn awaits_first_write_excludes_uav_views_through_the_heap_watch() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let plane = g
            .create_committed_texture2d(device, 4, 4, 61, ResourceStates::COMMON, None)
            .unwrap();
        assert!(g.sampled_texture_awaits_first_write(plane));
        assert!(!g.sampled_resource_has_uav(plane));
        // A UAV view written into a heap names the plane: the view-level
        // write watch sees it after the descriptor generation changed.
        let heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
        let dest = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        g.create_unordered_access_view(
            plane,
            &UnorderedAccessViewDesc {
                element_count: 1,
                stride_bytes: 0,
            },
            dest,
        )
        .unwrap();
        assert!(g.sampled_resource_has_uav(plane));
        // The resource-state form answers without any heap scan.
        g.resources.get_mut(&plane).unwrap().state = ResourceStates::UNORDERED_ACCESS;
        assert!(g.sampled_resource_has_uav(plane));
        assert!(!g.sampled_texture_awaits_first_write(plane));
    }

    #[test]
    fn placed_movie_plane_probes_once_per_frame_and_tracks_first_write() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&61u32.to_le_bytes());
        let mut m = GuestMemory::new();
        m.map_region(0x90000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let plane = g
            .create_phoenix_v16_msaa(
                device,
                PhoenixV16MsaaDesc {
                    base: 0x90000,
                    bytes: 16,
                    width: 4,
                    height: 4,
                    samples: 1,
                    mip_levels: 1,
                    depth: false,
                    clear,
                },
            )
            .unwrap();
        // Not an ordinary resource: the film test cannot see it, and its
        // one-mip one-byte shape is what the first-write guess admits.
        assert!(!g.sampled_texture_is_film(plane));
        assert!(g.sampled_texture_awaits_first_write(plane));

        let key = (g.sampled_registry_context(), plane.to_u64(), 0);
        let stored = || {
            let registry = TEX_HASH_REGISTRY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = &registry.states[&key];
            (
                state.first_blank,
                state.written,
                state.observed_writes,
                state.probes,
            )
        };

        // First read in frame 0: the once-per-frame check, no probe slot
        // (the rotation learns keys at the frame after their first sight).
        let (_, _, _, bytes, hash) = g
            .read_sampled_texture_level_with_hash(plane, &m, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!(bytes, vec![0; 16]);
        assert!(hash.is_some());
        assert_eq!(stored(), (true, false, 0, 1));

        // Same frame, guest rewrites the plane: no probe slot was spent and
        // the epoch is unchanged, so the once-per-frame gate serves the
        // legacy path (live bytes, no hash) and the stored state stands.
        // A second context must not restart the first context's rotation.
        let other = GraphicsContext::new();
        assert!(!other.sampled_first_write_probe_wants(plane, 0));
        m.write_bytes(0x90000, &[7; 16]).unwrap();
        let (_, _, _, bytes, hash) = g
            .read_sampled_texture_level_with_hash(plane, &m, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!(bytes, vec![7; 16]);
        assert_eq!(hash, None);
        assert_eq!(stored(), (true, false, 0, 1));

        // Next frame: the rotation admits it, the probe sees the change and
        // the plane is no longer "hot until first write".
        g.present_sequence = 1;
        let (_, _, _, bytes, hash) = g
            .read_sampled_texture_level_with_hash(plane, &m, TextureFormat::R8Unorm, 0)
            .unwrap();
        assert_eq!(bytes, vec![7; 16]);
        assert!(hash.is_some());
        assert_eq!(stored(), (true, true, 1, 2));
    }

    #[test]
    fn tiled_bc1_sampled_read_returns_linear_blocks() {
        // A single-level BC1 texture recorded with a tiled swizzle reads
        // back as tightly packed linear BC1 blocks. The tiled fixture is
        // authored with xenora-texture's own tile-from-linear placement
        // (independent of both detile implementations), and the sampled
        // read must reproduce the authored linear bytes whether the GPU
        // detile+upload path or the CPU fallback produced them.
        use xenora_texture::{BcFormat, SwizzleMode, TiledBcTextureDesc, TiledBcTextureLayout};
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
                Some(TextureFormat::Bc1Unorm),
                ResourceStates::COMMON,
                None,
            )
            .unwrap();

        let layout = TiledBcTextureLayout::new(TiledBcTextureDesc {
            width: 8,
            height: 8,
            mips: 1,
            layers: 1,
            format: BcFormat::Bc1,
            swizzle: SwizzleMode::Block4KBS,
            pipe_bank_xor: 0,
        })
        .unwrap();
        let linear: Vec<u8> = (0..layout.linear_layout().byte_len())
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(3))
            .collect();
        let footprint = layout.footprint(0, 0).unwrap();
        let tiled = footprint.surface.tile_from_linear(&linear).unwrap();
        assert_eq!(tiled.len(), layout.byte_len());
        g.resources.get_mut(&h).unwrap().data = tiled;
        g.swizzle_modes.insert(h, SwizzleMode::Block4KBS);

        let m = GuestMemory::new();
        let (format, width, height, bytes) = g
            .read_sampled_texture_level(h, &m, TextureFormat::Bc1Unorm, 0)
            .unwrap();
        assert_eq!((format, width, height), (TextureFormat::Bc1Unorm, 8, 8));
        assert_eq!(bytes, linear);
        // Multi-level / multi-mip tiled BC layouts stay unsupported.
        assert!(
            g.read_sampled_texture_level(h, &m, TextureFormat::Bc1Unorm, 1)
                .is_err()
        );
    }

    // The sampled BC read prefers the GPU detile. This pins the two GPU
    // routes to identical bytes so that preference can never change the
    // sampled result: `detile_tiled_bc` returns the pooled linear staging
    // buffer directly, while `upload_tiled_bc` + `read_linear_bytes`
    // detiles into that same buffer, blits every subresource into a BC
    // texture and copies it back. Multi-mip, multi-layer, non-tight
    // layout: a difference in subresource ordering, mip/layer slicing or
    // row pitch would show up here.
    #[cfg(feature = "gpu-tests")]
    #[test]
    fn gpu_detile_matches_texture_upload_readback_for_every_subresource() {
        use xenora_texture::{BcFormat, SwizzleMode, TiledBcTextureDesc, TiledBcTextureLayout};
        let context = xenora_metal::NativeCompute::new().expect("native Metal device");
        for format in [BcFormat::Bc1, BcFormat::Bc7] {
            let layout = TiledBcTextureLayout::new(TiledBcTextureDesc {
                width: 13,
                height: 11,
                mips: 4,
                layers: 2,
                format,
                swizzle: SwizzleMode::Block4KBS,
                pipe_bank_xor: 0,
            })
            .expect("valid tiled layout");
            // Tile padding is a sentinel so any padding leakage is visible.
            let mut tiled = vec![0xa5u8; layout.byte_len()];
            for layer in 0..2 {
                for mip in 0..4 {
                    let fp = layout.footprint(layer, mip).expect("tiled footprint");
                    let linear: Vec<u8> = (0..fp.linear_bytes)
                        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(mip as u8))
                        .collect();
                    let packed = fp.surface.tile_from_linear(&linear).expect("tile");
                    tiled[fp.offset..fp.offset + packed.len()].copy_from_slice(&packed);
                }
            }
            let upload = xenora_texture::TiledBcUpload::new(&layout, &tiled).expect("upload");

            let (direct, direct_report) =
                context.detile_tiled_bc(&upload).expect("direct GPU detile");
            let (texture, upload_report) =
                context.upload_tiled_bc(&upload).expect("GPU detile+upload");
            let readback = texture.read_linear_bytes().expect("linear readback");
            assert_eq!(
                direct, readback,
                "direct detile and upload+readback differ for {format:?}"
            );
            assert_eq!(direct_report.linear_bytes, readback.len());
            assert_eq!(upload_report.linear_bytes, readback.len());
            for layer in 0..2 {
                for mip in 0..4 {
                    let cpu = upload.linearize_cpu(layer, mip).expect("CPU linearize");
                    let fp = layout
                        .linear_layout()
                        .footprint(layer, mip)
                        .expect("linear footprint");
                    assert_eq!(
                        &direct[fp.offset..fp.offset + cpu.len()],
                        cpu.as_slice(),
                        "subresource layout differs for {format:?} layer {layer} mip {mip}"
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_a8_strip_reads_live_and_expands_alpha() {
        // The measured wave-29/30 shape: fmt65 (A8_UNORM), 128x1, one byte
        // per texel over a live guest span with no owning Xenora resource.
        let mut m = GuestMemory::new();
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let strip: Vec<u8> = (0..128u8).collect();
        m.write_bytes(0x100000, &strip).unwrap();

        let (format, width, height, bytes) =
            GraphicsContext::read_sparse_texture_srv_level(&m, 0x100000, 128, 65, 2, 128, 1)
                .unwrap();
        assert_eq!((format, width, height), (TextureFormat::Rgba8Unorm, 128, 1));
        assert_eq!(bytes.len(), 128 * 4);
        // A8 expansion preserves alpha and keeps RGB zero (the V36.9 rule).
        assert_eq!(&bytes[0..4], &[0, 0, 0, 0]);
        assert_eq!(&bytes[17 * 4..17 * 4 + 4], &[0, 0, 0, 17]);
        assert_eq!(&bytes[127 * 4..127 * 4 + 4], &[0, 0, 0, 127]);

        // Live read: a guest rewrite is observed on the next sample.
        m.write_bytes(0x100000 + 17, &[200]).unwrap();
        let (_, _, _, bytes) =
            GraphicsContext::read_sparse_texture_srv_level(&m, 0x100000, 128, 65, 2, 128, 1)
                .unwrap();
        assert_eq!(&bytes[17 * 4..17 * 4 + 4], &[0, 0, 0, 200]);

        // Honest refusals, no fabricated texels: wrong format, wrong
        // dimension, byte extent that is not width*height at 1 byte/texel,
        // a null address, and a span that no longer reads back.
        for args in [
            (128u64, 61u32, 2u32, 128u32, 1u32),
            (128, 65, 1, 128, 1),
            (64, 65, 2, 128, 1),
            (128, 65, 2, 0, 1),
        ] {
            let error = GraphicsContext::read_sparse_texture_srv_level(
                &m, 0x100000, args.0, args.1, args.2, args.3, args.4,
            )
            .expect_err("unsupported sparse shape must be refused");
            assert!(
                matches!(error, GraphicsError::Unsupported(_)),
                "shape refusal must be Unsupported, got {error:?}"
            );
        }
        assert_eq!(
            GraphicsContext::read_sparse_texture_srv_level(&m, 0, 128, 65, 2, 128, 1),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            GraphicsContext::read_sparse_texture_srv_level(&m, 0x200000, 128, 65, 2, 128, 1),
            Err(GraphicsError::InvalidDescriptor)
        );
    }

    #[test]
    fn sparse_a8_strip_sampled_draw_executes() {
        // End to end through the two arms that used to answer
        // InvalidDescriptor for every SparseTextureSrv:
        // validate_sampled_texture_binding and textured_draw_with_pipeline
        // (software reference backend).
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let srv_heap = g.create_descriptor_heap(device, 0, 4, true).unwrap();
        let sampler_heap = g.create_descriptor_heap(device, 1, 1, true).unwrap();

        let mut m = GuestMemory::new();
        m.map_region(0x100000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        // 64x1 here (the measured 128x1 shape is covered by the read-level
        // test above): the software textured-draw path caps decoded
        // texture extents at the loader's 64-wide fixture limit.
        let strip: Vec<u8> = (0..64u8).collect();
        m.write_bytes(0x100000, &strip).unwrap();

        let srv_dest = g.cpu_descriptor_handle_for_heap_start(srv_heap).unwrap();
        g.create_sparse_texture_srv(device, 0x100000, 64, 65, 2, 64, 1, srv_dest)
            .unwrap();
        let sampler_dest = g
            .cpu_descriptor_handle_for_heap_start(sampler_heap)
            .unwrap();
        g.create_sampler(&SamplerDesc::point_clamp(), sampler_dest)
            .unwrap();

        // One textured triangle (position float4 + uv float4 per vertex,
        // stride 32) covering a 4x1 viewport; u runs 0..1 across it.
        let vertices = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 96,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let positions: [[f32; 4]; 3] = [
            [-1.0, 1.0, 0.5, 1.0],
            [3.0, 1.0, 0.5, 1.0],
            [-1.0, -3.0, 0.5, 1.0],
        ];
        let texcoords: [[f32; 4]; 3] = [
            [0.0, 0.5, 0.0, 0.0],
            [1.0, 0.5, 0.0, 0.0],
            [0.0, 0.5, 0.0, 0.0],
        ];
        {
            let data = &mut g.resources.get_mut(&vertices).unwrap().data;
            for (slot, (position, texcoord)) in positions.iter().zip(&texcoords).enumerate() {
                for (word, value) in position.iter().chain(texcoord.iter()).enumerate() {
                    let at = slot * 32 + word * 4;
                    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
        }

        let signature = RootSignature {
            preserve_equal_com_layout: false,
            device,
            model: Rts0RootSignature {
                version: 0,
                flags: 0,
                parameters: Vec::new(),
                static_samplers: Vec::new(),
            },
            srv: Some(RequiredBinding::Table {
                parameter: 0,
                descriptor_offset: 0,
            }),
            sampler: Some(RequiredBinding::Table {
                parameter: 1,
                descriptor_offset: 0,
            }),
        };
        let mut bindings = TableBindings::default();
        bindings.srv_heap = Some(srv_heap.id);
        bindings.sampler_heap = Some(sampler_heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(srv_heap).unwrap());
        bindings.tables[1] = Some(
            g.gpu_descriptor_handle_for_heap_start(sampler_heap)
                .unwrap(),
        );
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(srv_heap).unwrap());
        bindings.table_revisions[1] = Some(g.descriptor_heap_revision(sampler_heap).unwrap());

        g.validate_sampled_texture_binding(&bindings, &signature, device, None)
            .unwrap();
        let (pixels, coverage) = g
            .textured_draw_with_pipeline(
                &m,
                &bindings,
                &signature,
                (Some(vertices), 0, 32),
                [0, 1, 2],
                ((4, 1), [9, 9, 9, 9]),
                (None, GraphicsBackendId::SoftwareReference),
                None,
            )
            .unwrap();
        assert_eq!(coverage, vec![true; 4]);
        // Barycentric u at pixel centres (x+0.5)/8 over the 64-wide strip:
        // texel indexes 4, 12, 20, 28; strip[i] == i, expanded as A8.
        assert_eq!(
            pixels,
            vec![
                0, 0, 0, 4, //
                0, 0, 0, 12, //
                0, 0, 0, 20, //
                0, 0, 0, 28,
            ]
        );
    }

    #[test]
    fn borrowed_linear_reads_live_guest_bytes_written_after_bind() {
        // The splash lifecycle in miniature: a borrowed-linear texture
        // is bound over a still-zero guest span (its creation shadow is
        // dropped by the bind), and the guest's upload lands afterwards.
        // The sampled read must return the live guest bytes, not the
        // zero shadow — a zero first sample therefore means the guest
        // span itself was zero at sample time. Row pitch 64*4 = 256 is
        // the linear shape gate's tight-pitch multiple.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        let h = g
            .create_borrowed_linear_texture(device, &m, 0x10000, 64, 2, TextureFormat::Rgba8Unorm)
            .unwrap();
        assert_eq!(g.resources[&h].guest_backing_addr, Some(0x10000));
        assert!(g.resources[&h].data.is_empty());
        assert!(g.sampled_texture_is_film(h));

        let empty = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(empty.3, vec![0u8; 512]);
        assert_eq!(
            GraphicsContext::sampled_read_trace_stats(&empty.3),
            (false, 0, [0, 0, 0, 0])
        );
        assert_eq!(
            empty.4,
            Some(GraphicsContext::sampled_texture_content_hash(&empty.3))
        );

        // Guest upload after binding (the XG CopyInto shape).
        let mut pixels = vec![0u8; 512];
        pixels[0..4].copy_from_slice(&[30, 0, 46, 255]);
        pixels[4..8].copy_from_slice(&[10, 20, 30, 255]);
        m.write_bytes(0x10000, &pixels).unwrap();

        let filled = g
            .read_sampled_texture_level_with_hash(h, &m, TextureFormat::Rgba8Unorm, 0)
            .unwrap();
        assert_eq!(filled.3, pixels);
        assert_eq!(
            filled.4,
            Some(GraphicsContext::sampled_texture_content_hash(&pixels))
        );
        assert_ne!(filled.4, empty.4);
        assert_eq!(
            GraphicsContext::sampled_read_trace_stats(&filled.3),
            (true, 7, [30, 0, 46, 255])
        );
    }
}
