// Phoenix CXLIX: bounded experimental display-resource allocation.
// Preserve observed resource metadata without claiming Xbox tiling support.
fn display_texture_flags_supported(flags: u32) -> bool {
    // Exact guest observations for the default and Series S profiles.
    // The high bits have no independently established mask semantics.
    matches!(flags, 0x0030_0005 | 0x00c0_0005)
}

#[test]
fn display_texture_flags_accept_only_observed_combinations() {
    for flags in [0x300005, 0xc00005] {
        assert!(display_texture_flags_supported(flags));
        for bit in 0..32 {
            assert!(!display_texture_flags_supported(flags ^ (1 << bit)));
        }
    }
    for flags in [0, 5, 0xf00005, 0xc00000] {
        assert!(!display_texture_flags_supported(flags));
    }
}

fn cxlix_create_committed_resource3_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled {
        return Err(FAULT);
    }

    let layout = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let clear = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let session = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let cast_count = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    let cast_formats = a.get(8, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(9, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(10, m).map_err(ExitReason::MemoryFault)?;

    if a.rdx == 0 || a.r9 == 0 || out == 0 || clear == 0 || iid == 0 {
        return Ok(INVALID);
    }

    let out_end = out.checked_add(8).ok_or(FAULT)?;

    let overlaps = |ptr: u64, len: u64| {
        ptr.checked_add(len)
            .is_none_or(|end| out < end && ptr < out_end)
    };

    if overlaps(a.rdx, 20) || overlaps(a.r9, 64) || overlaps(clear, 20) || overlaps(iid, 16) {
        return Ok(INVALID);
    }

    let mut o = objects.lock().unwrap();

    for &ptr in o.0.keys() {
        let len = m.heap_allocation_size(PROCESS_HEAP, ptr).ok_or(FAULT)?;

        if overlaps(ptr, len as u64) {
            return Ok(INVALID);
        }
    }

    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;

    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;

    if read_iid(m, iid)? != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }

    if a.r8 != 8 || layout != 3 || session != 0 || cast_count != 0 || cast_formats != 0 {
        eprintln!("[CXLIX] unsupported creation arguments");
        return Ok(UNSUPPORTED);
    }

    let mut heap = [0u8; 20];
    let mut raw = [0u8; 64];
    let mut optimized_clear = [0u8; 20];

    m.read_bytes(a.rdx, &mut heap)
        .map_err(ExitReason::MemoryFault)?;

    m.read_bytes(a.r9, &mut raw)
        .map_err(ExitReason::MemoryFault)?;

    m.read_bytes(clear, &mut optimized_clear)
        .map_err(ExitReason::MemoryFault)?;

    if read32(&heap, 0) != 1
        || read32(&heap, 4) != 0
        || read32(&heap, 8) != 0
        || read32(&heap, 12) != 1
        || read32(&heap, 16) != 1
    {
        eprintln!("[CXLIX] unsupported heap properties");
        return Ok(UNSUPPORTED);
    }

    let width = read64(&raw, 16);
    let height = read32(&raw, 24);
    let flags = read32(&raw, 48);

    if read32(&raw, 0) != 3
        || read64(&raw, 8) != 0
        || !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || read16(&raw, 28) != 1
        || read16(&raw, 30) != 1
        || read32(&raw, 32) != 28
        || read32(&raw, 36) != 1
        || read32(&raw, 40) != 0
        || read32(&raw, 44) != 0
        || !display_texture_flags_supported(flags)
        || raw[52..].iter().any(|&b| b != 0)
    {
        eprintln!(
            "[CXLIX] unsupported resource description width={width} height={height} flags={flags:#x}"
        );
        return Ok(UNSUPPORTED);
    }

    if read32(&optimized_clear, 0) != 28 || optimized_clear[4..].iter().any(|&b| b != 0) {
        eprintln!("[CXLIX] unsupported optimized clear value");
        return Ok(UNSUPPORTED);
    }

    let bytes = width
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(4))
        .ok_or(FAULT)?;

    const MAX_DISPLAY_RESOURCE: u64 = 64 * 1024 * 1024;
    const MAX_DISPLAY_TOTAL: u64 = 256 * 1024 * 1024;

    if bytes > MAX_DISPLAY_RESOURCE {
        return Ok(OUT_OF_MEMORY);
    }

    let total: u64 =
        o.0.values()
            .filter(|x| x.cxxviii_placed_desc.is_none())
            .filter_map(|x| x.resource.as_ref())
            .map(|r| r.bytes as u64)
            .sum();

    if total.saturating_add(bytes) > MAX_DISPLAY_TOTAL {
        eprintln!("[CXLIX] display resource budget exhausted");
        return Ok(OUT_OF_MEMORY);
    }

    let Some(device) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };

    if device.kind != Kind::Device {
        return Ok(INVALID);
    }

    if device.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }

    let dev = device.handle;
    let vt = o.2.clone();

    if vt.len() < 12 {
        return Err(FAULT);
    }

    let desc = ResourceDesc {
        dimension: ResourceDimension::Texture2D,
        width,
        height,
        depth_or_array_size: 1,
        mip_levels: 1,
        format_rgba8: true,
    };

    // Public enhanced-barrier mapping:
    // layout 3 = UNORDERED_ACCESS.
    let initial = ResourceStates::UNORDERED_ACCESS;

    let mut g = state.graphics.lock().unwrap();

    let handle = match g.create_committed_resource(dev, desc, initial, None) {
        Ok(h) => h,
        Err(error) => {
            eprintln!("[CXLIX] allocation failed: {error:?}");
            return Ok(OUT_OF_MEMORY);
        }
    };

    match allocate(m, &mut o, Kind::Resource, handle, Some(a.rcx), &vt) {
        Ok(Some(ptr)) => {
            o.0.get_mut(&ptr).ok_or(FAULT)?.resource = Some(ResourceInfo {
                bytes: bytes as usize,
                upload: None,
                dimension: ResourceDimension::Texture2D,
                width,
                height,
                mip_levels: 1,
                format: 28,
                initial_state: initial.0,
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });

            if let Err(error) = m.write_u64(out, ptr) {
                g.destroy_resource(handle).map_err(|_| FAULT)?;
                o.0.remove(&ptr);
                o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                m.release_heap_allocation(PROCESS_HEAP, ptr);
                return Err(ExitReason::MemoryFault(error));
            }

            eprintln!(
                "[CXLIX] committed texture object={ptr:#x} handle={handle:?} width={width} height={height} bytes={bytes} flags={flags:#x} layout={layout} state={:#x}",
                initial.0
            );

            Ok(0)
        }
        other => {
            g.destroy_resource(handle).map_err(|_| FAULT)?;

            match other {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

fn new_resource(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let initial = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let clear = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    if out != 0 {
        m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    }
    if read_iid(m, iid)? != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 || a.r9 == 0 {
        return Ok(INVALID);
    }

    if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
        let mut heap = [0u8; 20];
        let mut desc = [0u8; 56];

        if m.read_bytes(a.rdx, &mut heap).is_ok() && m.read_bytes(a.r9, &mut desc).is_ok() {
            eprintln!(
                "[CXCIV-resource] heap={heap:02x?} desc={desc:02x?} heap_flags={:#x} initial={initial:#x} clear={clear:#x} dimension={} width={} height={} depth={} mips={} format={} layout={} flags={:#x}",
                a.r8,
                read32(&desc, 0),
                read64(&desc, 16),
                read32(&desc, 24),
                read16(&desc, 28),
                read16(&desc, 30),
                read32(&desc, 32),
                read32(&desc, 44),
                read32(&desc, 48),
            );
        }
    }

    if a.r8 as u32 != 0 || clear != 0 {
        return Ok(UNSUPPORTED);
    }
    let mut heap = [0u8; 20];
    let mut raw = [0u8; 56];
    m.read_bytes(a.rdx, &mut heap)
        .map_err(ExitReason::MemoryFault)?;
    m.read_bytes(a.r9, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let heap_properties_type = read32(&heap, 0);
    let cpu_page_property = read32(&heap, 4);
    let memory_pool = read32(&heap, 8);
    // Abstract heap types (DEFAULT/UPLOAD/READBACK = 1/2/3 on the
    // console enum) require UNKNOWN cpu-page/pool words. CUSTOM (4)
    // is what DeviceGetCustomHeapProperties (device slot 26) returns
    // for every abstract type on this UMA, cache-coherent device, and
    // callers feed that record straight back into creation: accept
    // it with pool L0 (1; L1 does not exist on UMA) and map the
    // cpu-page property back to the abstract type it came from —
    // NOT_AVAILABLE is DEFAULT, WRITE_COMBINE is UPLOAD, and
    // WRITE_BACK is UPLOAD unless the caller asked for the
    // COPY_DEST initial state only READBACK buffers take (on a
    // cache-coherent UMA both abstract types convert to WRITE_BACK).
    let heap_type = match heap_properties_type {
        1 | 2 | 3 if cpu_page_property == 0 && memory_pool == 0 => heap_properties_type,
        // Observed Xbox READBACK creation passes the abstract READBACK
        // type (3) with CPU-page UNKNOWN (0) and UMA pool L0 (1).
        // Admit only that observed combination; other abstract types
        // keep requiring the UNKNOWN pool word.
        3 if cpu_page_property == 0 && memory_pool == 1 => 3,
        4 if memory_pool == 1 => match cpu_page_property {
            1 => 1,
            2 => 2,
            3 if initial == 0x400 => 3,
            3 => 2,
            _ => return Ok(UNSUPPORTED),
        },
        _ => return Ok(UNSUPPORTED),
    };
    if read32(&heap, 12) > 1 || read32(&heap, 16) > 1 {
        return Ok(UNSUPPORTED);
    }
    let width = read64(&raw, 16);
    let height = read32(&raw, 24);
    let depth = read16(&raw, 28);
    let mips = read16(&raw, 30);
    let actual_mips = if mips == 0 { 1 } else { mips };
    let format = read32(&raw, 32);
    let layout = read32(&raw, 44);
    let flags = read32(&raw, 48);
    let v366_rt = std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
        && heap_type == 1
        && read32(&raw, 0) == 3
        && actual_mips == 1
        && flags & 1 != 0
        && format != 28
        && crate::graphics_pipeline::phoenix_v36_6_color_bpp(format).is_some();

    // PHOENIX_GRAPHICS_BATCH_V4: shared layout decision for resource creation.
    let experimental_r8 = if super::xg_linear_computer::experimental_xg_enabled() {
        super::xg_linear_computer::phoenix_v4_surface_mode(&raw)
    } else {
        None
    };

    if (!matches!(read64(&raw, 8), 0 | 65536) && experimental_r8.is_none())
        || depth != 1
        || !(1..=12).contains(&actual_mips)
        || read32(&raw, 36) != 1
        || read32(&raw, 40) != 0
    {
        return Ok(UNSUPPORTED);
    }
    // READBACK heaps require a buffer in COPY_DEST state.
    if heap_type == 3
        && (read32(&raw, 0) != 1
            || initial != 0x400
            || flags != 0
            || mips != 1
            || width == 0
            || width > 16 * 1024 * 1024)
    {
        return Ok(UNSUPPORTED);
    }

    // Experimental authored layout mapping only. Not a verified Scarlett ABI.
    // Keep this disabled by default; unknown layouts and flags stay rejected.
    let standard_swizzle = if experimental_r8.is_some()
        || std::env::var_os("XENORA_EXPERIMENTAL_STANDARD_TILED_TEXTURES").is_some_and(|v| v == "1")
    {
        use xenora_texture::SwizzleMode;
        match experimental_r8.unwrap_or(layout) {
            0x101 => Some(SwizzleMode::Micro256BS),
            0x105 => Some(SwizzleMode::Block4KBS),
            0x109 => Some(SwizzleMode::Block64KBS),
            _ => None,
        }
    } else {
        None
    };
    let (dimension, bytes, rgba8, tex_format) = match read32(&raw, 0) {
        3 if standard_swizzle.is_some()
            && heap_type == 1
            && (1..=u64::from(crate::graphics::MAX_STANDARD_TILED_DIMENSION)).contains(&width)
            && (1..=crate::graphics::MAX_STANDARD_TILED_DIMENSION).contains(&height)
            && mips == 1
            && depth == 1
            && matches!(format, 28 | 61)
            && (flags == 0 || experimental_r8.is_some())
            && initial == 0 =>
        {
            let Some((bytes, _)) = super::xg_linear_computer::compute_surface_allocation(&raw)
                .or_else(|| {
                    experimental_r8.and_then(|_| {
                        super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
                    })
                })
            else {
                return Ok(UNSUPPORTED);
            };
            (
                ResourceDimension::Texture2D,
                bytes,
                format == 28,
                TextureFormat::from_dxgi(format),
            )
        }
        1 if width > 0
            && height == 1
            && actual_mips == 1
            && format == 0
            && layout == 1
            && matches!(flags, 0 | 4) =>
        {
            if (heap_type == 2 && initial != GENERIC_READ)
                || (heap_type == 1
                    && !matches!(initial, 0 | 1 | 2 | 8 | 0x40 | 0x80 | 0x400 | 0x800))
            {
                return Ok(UNSUPPORTED);
            }
            (ResourceDimension::Buffer, width, false, None)
        }
        3 if heap_type == 1
            && (1..=4096).contains(&width)
            && (1..=4096).contains(&height)
            && (matches!(format, 28 | 29 | 42 | 71 | 87 | 91 | 40 | 45) || v366_rt)
            && layout == 0
            && flags & !7 == 0
            && matches!(
                initial,
                0 | 4 | 8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x400 | 0x800
            ) =>
        {
            let max_dim = width.max(u64::from(height));
            if (1u64 << (actual_mips - 1)) > max_dim {
                return Ok(UNSUPPORTED);
            }
            if let Some(tf) = TextureFormat::from_dxgi(format) {
                let sz = tf.level_offset(width as u32, height, u32::from(actual_mips));
                (
                    ResourceDimension::Texture2D,
                    sz as u64,
                    format == 28,
                    Some(tf),
                )
            } else {
                (
                    ResourceDimension::Texture2D,
                    width
                        * u64::from(height)
                        * if v366_rt {
                            crate::graphics_pipeline::phoenix_v36_6_color_bpp(format).unwrap()
                                as u64
                        } else {
                            4
                        },
                    !v366_rt && matches!(format, 28 | 29 | 87 | 91),
                    None,
                )
            }
        }
        _ => return Ok(UNSUPPORTED),
    };
    if bytes > MAX_RESOURCE_BYTES as u64 {
        return Ok(OUT_OF_MEMORY);
    }
    let bytes = bytes as usize;
    let mut o = objects.lock().unwrap();
    let Some(device) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    if device.kind != Kind::Device {
        return Ok(INVALID);
    }
    if device.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let dev = device.handle;
    if out == 0 {
        return Ok(1);
    }
    // Count only resources created through this generic path. Display
    // surfaces have their own larger budget in CXLIX and must not starve
    // later committed resources (the title creates its display targets
    // before its query readback buffers).
    let total: usize =
        o.0.values()
            .filter(|x| x.generic_resource_budgeted)
            .filter_map(|x| x.resource.as_ref().map(|r| r.bytes))
            .sum();
    if total.saturating_add(bytes) > MAX_TOTAL_RESOURCE_BYTES
        || o.0.len() >= PHOENIX_CXXIII_MAX_COM_OBJECTS
    {
        return Ok(OUT_OF_MEMORY);
    }
    let backing = if matches!(heap_type, 2 | 3) {
        let Ok(at) = m.map_com_object_allocation(bytes) else {
            return Ok(OUT_OF_MEMORY);
        };
        Some(at)
    } else {
        None
    };
    let desc = ResourceDesc {
        dimension,
        width,
        height,
        depth_or_array_size: depth,
        mip_levels: actual_mips,
        format_rgba8: rgba8,
    };
    let mut g = state.graphics.lock().unwrap();
    let use_tex_mips = tex_format.is_some()
        && (actual_mips > 1
            || (width <= u64::from(MAX_TEXTURE_DIMENSION) && height <= MAX_TEXTURE_DIMENSION));
    let created = if let Some(swizzle) = standard_swizzle {
        let mut tiled = Vec::new();
        if tiled.try_reserve_exact(bytes).is_err() {
            return Ok(OUT_OF_MEMORY);
        }
        tiled.resize(bytes, 0);
        g.create_committed_standard_texture2d_format(
            dev,
            width as u32,
            height,
            tex_format.expect("validated format"),
            swizzle,
            &tiled,
        )
    } else if use_tex_mips {
        g.create_committed_texture2d_mips(
            dev,
            width as u32,
            height,
            u32::from(actual_mips),
            format,
            ResourceStates(initial),
            backing,
        )
    } else {
        g.create_committed_resource_with_texture_format(
            dev,
            desc,
            tex_format,
            ResourceStates(initial),
            backing,
        )
    };
    let h = match created {
        Ok(h) => h,
        Err(_) => {
            if let Some(at) = backing {
                m.release_heap_allocation(PROCESS_HEAP, at);
            }
            return Ok(UNSUPPORTED);
        }
    };
    if v366_rt {
        if standard_swizzle.is_some() || g.phoenix_v36_6_set_attachment_format(h, format).is_err() {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            return Ok(UNSUPPORTED);
        }
        eprintln!("[PHOENIX-V36.6-RESOURCE] dxgi={format} extent={width}x{height} bytes={bytes}");
    }
    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), vt) {
        Ok(Some(ptr)) => {
            let object = o.0.get_mut(&ptr).unwrap();
            object.resource = Some(ResourceInfo {
                bytes,
                upload: backing,
                dimension,
                width,
                height,
                mip_levels: actual_mips,
                format,
                initial_state: initial,
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });
            object.generic_resource_budgeted = true;
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            if let Some(at) = backing
                && !m.release_heap_allocation(PROCESS_HEAP, at)
            {
                return Err(FAULT);
            }
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
fn valid_range(m: &GuestMemory, ptr: u64, size: usize) -> Result<bool, ExitReason> {
    if ptr == 0 {
        return Ok(true);
    }
    let mut raw = [0u8; 16];
    m.read_bytes(ptr, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    Ok(read64(&raw, 0) <= size as u64 && read64(&raw, 8) <= size as u64)
}
fn resource_map(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    if a.rdx as u32 != 0 {
        return Ok(INVALID);
    }
    let mut o = objects.lock().unwrap();
    let Some(info) = o.0.get_mut(&a.rcx).and_then(|x| x.resource.as_mut()) else {
        return Ok(INVALID);
    };
    let Some(at) = info.upload else {
        return Ok(UNSUPPORTED);
    };
    if !valid_range(m, a.r8, info.bytes)? {
        return Ok(INVALID);
    }
    let Some(next) = info.maps.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    if a.r9 != 0 {
        m.write_u64(a.r9, at).map_err(ExitReason::MemoryFault)?;
    }
    info.maps = next;
    Ok(0)
}
fn resource_unmap(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let mut o = objects.lock().unwrap();
    let Some(info) = o.0.get_mut(&a.rcx).and_then(|x| x.resource.as_mut()) else {
        return Err(FAULT);
    };
    if a.rdx as u32 != 0
        || info.upload.is_none()
        || info.maps == 0
        || !valid_range(m, a.r8, info.bytes)?
    {
        return Err(FAULT);
    }
    info.maps -= 1;
    Ok(0)
}
fn list_copy_buffer(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let src_offset = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let count = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let alloc =
        o.0.get(&list.parent.ok_or(FAULT)?)
            .filter(|x| x.kind == Kind::Allocator)
            .ok_or(FAULT)?;
    let dst =
        o.0.get(&a.rdx)
            .filter(|x| x.kind == Kind::Resource)
            .ok_or(FAULT)?;
    let src =
        o.0.get(&a.r9)
            .filter(|x| x.kind == Kind::Resource)
            .ok_or(FAULT)?;
    let di = dst.resource.as_ref().ok_or(FAULT)?;
    let si = src.resource.as_ref().ok_or(FAULT)?;
    if dst.parent != alloc.parent
        || src.parent != alloc.parent
        || di.dimension != ResourceDimension::Buffer
        || si.dimension != ResourceDimension::Buffer
        || count == 0
    {
        return Err(FAULT);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .phoenix_v27_cmd_copy_buffer_region(
            list.handle,
            dst.handle,
            a.r8,
            src.handle,
            src_offset,
            count,
        )
        .map_err(|_| FAULT)?;
    Ok(0)
}
