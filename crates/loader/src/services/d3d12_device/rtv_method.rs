fn rtv_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let mut o = objects.lock().unwrap();
    match name {
        "RtvIncrement" => {
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            Ok(if (a.rdx as u32) <= 3 {
                RTV_INCREMENT
            } else {
                0
            })
        }
        "HeapGetDesc" => {
            if a.rdx == 0 {
                return Err(FAULT);
            }
            m.check_write(a.rdx, 16).map_err(ExitReason::MemoryFault)?;
            let obj = o.0.get(&a.rcx).ok_or(FAULT)?;
            let (ty, count, flags) = match obj.kind {
                Kind::RtvHeap => {
                    let heap = obj.rtv.as_ref().ok_or(FAULT)?;
                    (heap.heap_type, heap.slots.len() as u32, 0u32)
                }
                Kind::ViewHeap => {
                    let (ty, count, sv) = state
                        .graphics
                        .lock()
                        .unwrap()
                        .descriptor_heap_info(obj.handle)
                        .map_err(|_| FAULT)?;
                    (ty, count, u32::from(sv))
                }
                _ => return Err(FAULT),
            };
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(&ty.to_le_bytes());
            raw[4..8].copy_from_slice(&count.to_le_bytes());
            raw[8..12].copy_from_slice(&flags.to_le_bytes());
            raw[12..16].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(a.rdx, &raw)
                .map_err(ExitReason::MemoryFault)?;
            Ok(a.rdx)
        }
        "RtvCpuStart" | "HeapCpuStartAbi" => {
            if name == "RtvCpuStart" && a.rdx == 0 {
                return Err(FAULT);
            }
            let obj = o.0.get(&a.rcx).ok_or(FAULT)?;
            let start = match obj.kind {
                Kind::RtvHeap => obj.rtv.as_ref().ok_or(FAULT)?.base,
                Kind::ViewHeap => {
                    state
                        .graphics
                        .lock()
                        .unwrap()
                        .cpu_descriptor_handle_for_heap_start(obj.handle)
                        .map_err(|_| FAULT)?
                        .0
                }
                _ => return Err(FAULT),
            };
            if name == "RtvCpuStart" {
                m.write_u64(a.rdx, start).map_err(ExitReason::MemoryFault)?;
                Ok(a.rdx)
            } else {
                Ok(start)
            }
        }
        "HeapGpuStart" | "HeapGpuStartAbi" => {
            if name == "HeapGpuStart" && a.rdx == 0 {
                return Err(FAULT);
            }
            let obj =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::ViewHeap)
                    .ok_or(FAULT)?;
            let start = state
                .graphics
                .lock()
                .unwrap()
                .gpu_descriptor_handle_for_heap_start(obj.handle)
                .map_err(|_| FAULT)?
                .0;
            if name == "HeapGpuStart" {
                m.write_u64(a.rdx, start).map_err(ExitReason::MemoryFault)?;
                Ok(a.rdx)
            } else {
                Ok(start)
            }
        }
        "CreateCbv" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r8);

            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) || slot.is_none() {
                if trace {
                    eprintln!(
                        "[CXLI] CreateCbv invalid device or destination dest={:#x} slot={slot:?}",
                        a.r8
                    );
                }
                return Err(FAULT);
            }

            let mut va = 0u64;
            let mut size = 0u32;

            if a.rdx != 0 {
                let mut raw = [0u8; 16];

                m.read_bytes(a.rdx, &mut raw)
                    .map_err(ExitReason::MemoryFault)?;

                va = read64(&raw, 0);
                size = read32(&raw, 8);
            }

            let experimental = std::env::var_os("XENORA_CXLI_NULL_CBV").is_some();

            let explicit_null = experimental && a.rdx != 0 && va == 0 && size == 0;

            let result = (|| -> Result<(), &'static str> {
                if a.rdx == 0 || explicit_null {
                    state
                        .graphics
                        .lock()
                        .unwrap()
                        .create_null_constant_buffer_view(CpuDescriptorHandle(a.r8))
                        .map_err(|_| "null CBV destination rejected")?;

                    return Ok(());
                }

                let console_128 = size == 128
                    && std::env::var_os("XENORA_EXPERIMENTAL_CONSOLE_CBV128")
                        .is_some_and(|value| value == "1");
                let console_16 = std::env::var_os("XENORA_PHOENIX_V60_CBV_STRIDE16")
                    .is_some_and(|value| value == "1");
                let valid_shape = if console_16 {
                    va.is_multiple_of(16)
                        && size != 0
                        && size.is_multiple_of(16)
                        && size <= 65536
                } else if console_128 {
                    va.is_multiple_of(128)
                } else {
                    va.is_multiple_of(256) && size != 0 && size.is_multiple_of(256) && size <= 65536
                };
                if !valid_shape {
                    return Err("CBV address or size violates the 256-byte D3D12 contract");
                }
                let device = o.0.get(&a.rcx).ok_or("CBV device missing")?.handle;
                let mapped = state
                    .graphics
                    .lock()
                    .unwrap()
                    .translate_gpu_address(device, va, u64::from(size))
                    .ok();
                let (resource, offset, created) = if let Some(mapped) = mapped {
                    if resolve_upload_buffer(&o, a.rcx, va, size as usize).is_none()
                        && m.clxxvii_sparse_backing(va, u64::from(size)).is_none()
                    {
                        return Err("CBV mapped guest backing is no longer live");
                    }
                    (mapped.0, mapped.1, false)
                } else if let Some(upload) = resolve_upload_buffer(&o, a.rcx, va, size as usize) {
                    (upload.0, upload.1, false)
                } else {
                    // Register only a live, readable committed XMem span. The
                    // resource borrows guest memory; read_resource validates
                    // that backing again when a submitted draw consumes it.
                    m.clxxvii_sparse_backing(va, u64::from(size))
                        .ok_or("CBV GPU address is not a live mapped guest range")?;
                    let mut graphics = state.graphics.lock().unwrap();
                    let resource = graphics
                        .create_committed_resource(
                            device,
                            ResourceDesc {
                                dimension: ResourceDimension::Buffer,
                                width: u64::from(size),
                                height: 1,
                                depth_or_array_size: 1,
                                mip_levels: 1,
                                format_rgba8: false,
                            },
                            ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                            Some(va),
                        )
                        .map_err(|_| "CBV guest buffer registration failed")?;
                    if let Err(_) = graphics.reserve_gpu_address(device, va, u64::from(size)) {
                        let _ = graphics.destroy_resource(resource);
                        return Err("CBV GPU address reservation conflicts");
                    }
                    if graphics
                        .map_gpu_address(device, va, u64::from(size), resource, 0)
                        .is_err()
                    {
                        let _ = graphics.release_gpu_address(device, va);
                        let _ = graphics.destroy_resource(resource);
                        return Err("CBV guest buffer mapping failed");
                    }
                    (resource, 0, true)
                };

                let mut graphics = state.graphics.lock().unwrap();
                let desc = ConstantBufferViewDesc {
                    offset_bytes: offset as u64,
                    size_bytes: size,
                };
                let result = if console_16 {
                    graphics.create_console_constant_buffer_view_16(
                        resource,
                        &desc,
                        CpuDescriptorHandle(a.r8),
                    )
                } else if console_128 {
                    graphics.create_console_constant_buffer_view_128(
                        resource,
                        &desc,
                        CpuDescriptorHandle(a.r8),
                    )
                } else {
                    graphics.create_constant_buffer_view(resource, &desc, CpuDescriptorHandle(a.r8))
                };
                if result.is_err() {
                    if created {
                        let _ = graphics.unmap_gpu_address(device, va);
                        let _ = graphics.release_gpu_address(device, va);
                        let _ = graphics.destroy_resource(resource);
                    }
                    return Err("CBV resource or range rejected");
                }

                Ok(())
            })();

            if trace {
                eprintln!(
                    "[CXLI] CreateCbv desc={:#x} dest={:#x} va={:#x} size={} slot={slot:?} explicit_null={} result={result:?}",
                    a.rdx, a.r8, va, size, explicit_null
                );
            }

            if trace && result.is_ok() {
                static CBV_RECORD_TRACE: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CBV_RECORD_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
                    let mut record = [0u8; 32];
                    let readable = m.read_bytes(a.r8, &mut record).is_ok();
                    eprintln!(
                        "[PHOENIX-CBV-SOURCE-RECORD] dest={:#x} slot={slot:?} readable={readable} record={record:02x?}",
                        a.r8
                    );
                }
            }

            // PHOENIX-CBV-GUEST-RECORD: on the console, CreateCbv writes the
            // hardware descriptor record into the destination heap slot's
            // guest memory, and titles transport it to their bound heap with
            // a plain-store copy from that address (no CopyDescriptors call
            // reaches this device in the splash flow: wr102 shows 11 sampler
            // copies total and zero CBV copies, while the bound cursor slot
            // in heap 601 reads all-zero guest bytes). Encode the same
            // 16-byte console record the draw-time parser
            // (`phoenix_guest_record_cbv`, submit_sync) accepts: dwords 0-1
            // address, dword2 size in 16-byte units, dword3 0x0002_403C; the
            // remaining dwords are zero. This is the layout of
            // `Descriptor::console_cbv_record` in handles.rs, inlined here
            // because that helper is module-private to handles.rs; deduplicate
            // by widening its visibility when that file is next touched.
            // A destination VA that guest memory cannot write (synthetic
            // test handles) keeps the successful host-slot creation and logs
            // the failure instead of faulting the guest call.
            if result.is_ok() && a.rdx != 0 && !explicit_null && va != 0 && size % 16 == 0 {
                let mut record = [0u8; 32];
                record[0..4].copy_from_slice(&(va as u32).to_le_bytes());
                record[4..8]
                    .copy_from_slice(&(((va >> 32) as u32 & 0xffff) | (16 << 16)).to_le_bytes());
                record[8..12].copy_from_slice(&(size / 16).to_le_bytes());
                record[12..16].copy_from_slice(&0x0002_403Cu32.to_le_bytes());
                if let Err(e) = m.write_bytes(a.r8, &record) {
                    eprintln!(
                        "[PHOENIX-CBV-RECORD-WRITE] dest={:#x} slot={slot:?} va={va:#x} size={size} err={e:?}",
                        a.r8
                    );
                }
            }

            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateSrv" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();
            let mut format = 0;
            let mut dimension = 0;
            let mut mapping = 0;
            let mut buffer_flags = None;
            let mut fields = [0u32; 4];
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9);
            let result = (|| -> Result<(), &'static str> {
                if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                    return Err("invalid device");
                }
                if slot.is_none() {
                    return Err("destination is not a slot in this device's view heap");
                }
                if a.rdx == 0 && a.r8 == 0 {
                    return Err("null resource requires explicit description");
                }
                let srv_desc = if a.r8 == 0 {
                    ShaderResourceViewDesc {
                        format: 28,
                        view_dimension: SrvDimension::Texture2D,
                        most_detailed_mip: 0,
                        mip_levels: u32::MAX,
                    }
                } else {
                    let mut header = [0u8; 12];
                    m.read_bytes(a.r8, &mut header)
                        .map_err(|_| "unreadable SRV description header")?;
                    format = read32(&header, 0);
                    dimension = read32(&header, 4);
                    mapping = read32(&header, 8);
                    let packed = std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some();
                    if trace {
                        let mut words = [None; 10];
                        for (i, word) in words.iter_mut().enumerate() {
                            let mut bytes = [0u8; 4];
                            if let Some(addr) = a.r8.checked_add((i * 4) as u64) {
                                if m.read_bytes(addr, &mut bytes).is_ok() {
                                    *word = Some(u32::from_le_bytes(bytes));
                                }
                            }
                        }
                        eprintln!("[CXXXV] SRV raw words={words:08x?}");
                        eprintln!(
                            "[CXXXV] packed mip={:?} levels={:?} lod={:?}; aligned mip={:?} levels={:?} lod={:?}",
                            words[3], words[4], words[5], words[4], words[5], words[6]
                        );
                    }
                    let parsed = read_srv_fields(m, a.r8, dimension, packed)?;
                    buffer_flags = (dimension == 1).then_some(parsed[4]);
                    if dimension == 2 && a.rdx != 0 && !packed && format == 41 {
                        fields.copy_from_slice(&parsed[..4]);
                        if mapping != 5768 || fields[0] != 0 || !matches!(fields[1], 1 | u32::MAX)
                            || fields[2] != 0
                        {
                            return Err("unsupported R32F Texture1D SRV fields");
                        }
                        return placed_r32f_1d_view(&o, state, m, a, a.r9, false);
                    }
                    if dimension == 8 && a.rdx != 0 && !packed
                        && (format == 10 || crate::graphics::tiled_view_block(format).is_some()) {
                        fields.copy_from_slice(&parsed[..4]);
                        let clamp = a.r8.checked_add(24).ok_or("volume SRV overflow")?;
                        if mapping != 5768 || fields[0] != 0 || !matches!(fields[1], 1 | u32::MAX)
                            || m.read_u32(clamp).map_err(|_| "unreadable volume LOD")? != 0
                        {
                            return Err("unsupported volume SRV fields");
                        }
                        return placed_volume_view(&o, state, m, a, a.r9, format, None);
                    }
                    let view_dimension = if packed && dimension == 3 {
                        SrvDimension::Texture2D
                    } else {
                        srv_dimension_from_d3d12(dimension).ok_or("unsupported SRV dimension")?
                    };
                    // V36.9: the native A8 resource owns an R8 storage texture.
                    // A typed view preserves A8 semantics; no RGBA8 alias or
                    // fabricated pixels are installed by descriptor creation.
                    if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                        && matches!(format, 65 | 87)
                        && a.rdx != 0
                    {
                        fields.copy_from_slice(&parsed[..4]);
                        if view_dimension != SrvDimension::Texture2D
                            || dimension != 4
                            || mapping != 5768
                            || fields != [0, 1, 0, 0]
                        {
                            return Err("unsupported A8 SRV shape");
                        }
                        let res = o.0.get(&a.rdx).ok_or("unknown A8 resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("missing A8 resource metadata")?;
                        let raw = res
                            .cxxviii_placed_desc
                            .as_ref()
                            .ok_or("missing A8 placed descriptor")?;
                        if info.device_ptr != a.rcx
                            || info.dimension != ResourceDimension::Texture2D
                            || info.format != format
                            || info.mip_levels != 1
                            || read32(raw, 36) != 1
                            || read16(raw, 28) != 1
                            || info.flags & 8 != 0
                        {
                            return Err("incompatible A8 resource");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v370_create_color_srv(
                                res.handle,
                                format,
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "A8 SRV destination or native resource rejected")?;
                        eprintln!(
                            "[PHOENIX-V37.0-COLOR-SRV] resource={:#x} dest={:#x} format={format} mip=0 levels=1",
                            a.rdx, a.r9
                        );
                        return Ok(());
                    }
                    if a.rdx != 0 && view_dimension == SrvDimension::Texture2DMs {
                        // The MSAA view union has one unused word, not a mip range.
                        // The view is an explicit descriptor on a retained native
                        // texture. No synthetic null SRV or regular 2D substitution.
                        fields.copy_from_slice(&parsed[..4]);
                        if mapping != 5768 {
                            return Err("unsupported MSAA component mapping");
                        }
                        let res = o.0.get(&a.rdx).ok_or("unknown MSAA resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("MSAA resource metadata missing")?;
                        if info.device_ptr != a.rcx
                            || info.dimension != ResourceDimension::Texture2D
                        {
                            return Err("foreign or invalid MSAA resource");
                        }
                        let raw = res
                            .cxxviii_placed_desc
                            .as_ref()
                            .ok_or("MSAA placement description missing")?;
                        if read32(raw, 36) <= 1 || read16(raw, 28) != 1 || read16(raw, 30) != 1 {
                            return Err("not a single-layer MSAA texture");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v17_create_msaa_srv(
                                res.handle,
                                format,
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "MSAA view format or destination rejected")?;
                        eprintln!(
                            "[PHOENIX-V17-MSAA-SRV] resource={:#x} format={format} samples={} dest={:#x}",
                            a.rdx,
                            read32(raw, 36),
                            a.r9
                        );
                        return Ok(());
                    }
                    if view_dimension == SrvDimension::RaytracingAccelerationStructure {
                        return Err("raytracing acceleration structure SRV unsupported");
                    }
                    let texture2d = view_dimension == SrvDimension::Texture2D;
                    let texture1d = view_dimension == SrvDimension::Texture1D;
                    let buffer = view_dimension == SrvDimension::Buffer;
                    fields.copy_from_slice(&parsed[..4]);
                    if a.rdx == 0 && mapping != 5768 {
                        return Err("unsupported component mapping");
                    }
                    let zero_null = a.rdx == 0
                        && experimental_zero_mip_null_srv(
                            std::env::var_os("XENORA_CXXXVI_NULL_HEADER").is_some(),
                            format,
                            dimension,
                            mapping,
                            &parsed,
                        );
                    if zero_null {
                        if trace {
                            eprintln!(
                                "[CXXXIX] experimental zero-filled null SRV admitted dimension={dimension} format={format}"
                            );
                        }
                    } else if a.rdx == 0 {
                        // A null view without the experimental zero-union policy
                        // still has to describe one of the supported families.
                        if texture1d {
                            if format != 42 {
                                return Err("unsupported Texture1D null SRV format");
                            }
                            if fields[1] == 0 {
                                return Err("zero Texture1D SRV mip count");
                            }
                            let lod = f32::from_bits(fields[2]);
                            if !lod.is_finite() || lod < 0.0 {
                                return Err("invalid Texture1D SRV minimum LOD clamp");
                            }
                        } else if texture2d {
                            if fields[1] == 0 {
                                return Err("zero SRV mip count");
                            }
                            if fields[2] != 0 {
                                return Err("unsupported SRV plane slice");
                            }
                            if !f32::from_bits(fields[3]).is_finite()
                                || f32::from_bits(fields[3]) < 0.0
                            {
                                return Err("invalid SRV minimum LOD clamp");
                            }
                            // PHOENIX_V70_SRV_FMT42: R32_UINT (42) admitted for
                            // the guest's observed SW_256B_D placed texture;
                            // rerun #22 stopped at CreateSrv on this whitelist.
                            // PHOENIX_V70_SRV_FMT26: R11G11B10_FLOAT (26) likewise for
                            // the guest's mipmapped SW_256B_D texture (rerun #26).
                            // PHOENIX_V70_SRV_FMT62: R8_UINT (62) for the
                            // guest's placed 640x360 texture (rerun #30).
                            // PHOENIX_V70_SRV_FMT21: typeless depth-companion
                            // SRV (21) over the placed fmt19 depth texture.
                            // PHOENIX_V77_SRV_FMT34: R16G16_FLOAT (34) for the
                            // guest's placed 256x256 texture (run 50); the
                            // resource-backed whitelist below mirrors this.
                            if !matches!(
                                format,
                                2 | 3
                                    | 4
                                    | 10
                                    | 11
                                    | 12
                                    | 13
                                    | 14
                                    | 16
                                    | 17
                                    | 18
                                    | 21
                                    | 24
                                    | 25
                                    | 26
                                    | 28
                                    | 29
                                    | 30
                                    | 31
                                    | 32
                                    | 34
                                    | 35
                                    | 36
                                    | 37
                                    | 38
                                    | 41
                                    | 42
                                    | 43
                                    | 49
                                    | 50
                                    | 51
                                    | 52
                                    | 54
                                    | 56
                                    | 57
                                    | 58
                                    | 59
                                    | 61
                                    | 62
                                    | 63
                                    | 64
                                    | 65
                                    | 71
                                    | 87
                                    | 91
                            ) {
                                return Err("unsupported Texture2D SRV format");
                            }
                        } else if buffer {
                            // Buffer null views are retained as typed descriptors,
                            // but buffer shader execution remains outside the
                            // supported graphics subset.
                            if (parsed[4] & !1) != 0 || fields[2] == 0 {
                                return Err("invalid or unsupported buffer SRV fields");
                            }
                            if format == 0 && fields[3] == 0 {
                                return Err("structured buffer SRV requires stride");
                            }
                            if format != 0 && fields[3] != 0 {
                                return Err("typed buffer SRV must have zero stride");
                            }
                        } else {
                            return Err("unsupported null SRV dimension");
                        }
                    } else if buffer {
                        // PHOENIX_V71_STRUCTURED_SRV: structured buffer view
                        // (UNKNOWN format, nonzero stride) over a placed
                        // buffer resource; range validated in graphics.
                        // fields[] follows the Xbox SRV layout (first u64,
                        // count, stride) as in the RawSrvX trace.
                        // R32_TYPELESS uses four-byte elements only with the RAW flag.
                        let raw = format == 39;
                        let element_bytes = if raw {
                            Some(4)
                        } else {
                            crate::graphics::typed_buffer_element_bytes(format)
                        };
                        if let Some(stride) = element_bytes {
                            if fields[3] != 0 || fields[2] == 0 || parsed[4] != u32::from(raw) || mapping != 5768 {
                                return Err("invalid buffer SRV stride, count, flags or mapping");
                            }
                            let first_elem = u64::from(fields[0]) | (u64::from(fields[1]) << 32);
                            let offset = first_elem
                                .checked_mul(stride)
                                .ok_or("buffer SRV offset overflow")?;
                            let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                            let info = res
                                .resource
                                .as_ref()
                                .ok_or("SRV object is not a resource")?;
                            if info.device_ptr != a.rcx {
                                return Err("resource belongs to another device");
                            }
                            if info.dimension != ResourceDimension::Buffer {
                                return Err("buffer SRV resource is not a buffer");
                            }
                            if raw {
                                return state.graphics.lock().map_err(|_| "graphics lock unavailable")?
                                    .create_raw_buffer_shader_resource_view(
                                        res.handle, offset, fields[2], CpuDescriptorHandle(a.r9),
                                    )
                                    .map_err(|_| "raw buffer SRV range or destination rejected");
                            }
                            state
                                .graphics
                                .lock()
                                .unwrap()
                                .create_typed_buffer_shader_resource_view(
                                    res.handle,
                                    format,
                                    offset,
                                    fields[2],
                                    CpuDescriptorHandle(a.r9),
                                )
                                .map_err(|_| "typed buffer SRV range or destination rejected")?;
                            return Ok(());
                        }
                        if format != 0 || fields[3] == 0 || fields[2] == 0 {
                            return Err("unsupported resource-backed buffer SRV form");
                        }
                        let first = u64::from(fields[0]) | (u64::from(fields[1]) << 32);
                        let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                        let info = res
                            .resource
                            .as_ref()
                            .ok_or("SRV object is not a resource")?;
                        if info.device_ptr != a.rcx {
                            return Err("resource belongs to another device");
                        }
                        if info.dimension != ResourceDimension::Buffer {
                            return Err("structured SRV resource is not a buffer");
                        }
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .create_structured_buffer_shader_resource_view(
                                res.handle,
                                first,
                                fields[2],
                                fields[3],
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "structured SRV range or destination rejected")?;
                        return Ok(());
                    } else {
                        // Resource-backed views remain restricted to the
                        // single-slice Texture2D subset the renderer executes.
                        if !texture2d {
                            return Err("resource-backed SRV of unsupported dimension");
                        }
                        if fields[1] == 0 {
                            return Err("zero SRV mip count");
                        }
                        let stencil_plane = format == 22 && fields[2] == 1;
                        if fields[2] != 0 && !stencil_plane {
                            return Err("unsupported SRV plane slice");
                        }
                        if stencil_plane {
                            let res = o.0.get(&a.rdx).ok_or("unknown stencil SRV resource")?;
                            let info = res
                                .resource
                                .as_ref()
                                .ok_or("stencil SRV object is not a resource")?;
                            if info.device_ptr != a.rcx
                                || !stencil_srv_resource_compatible(
                                    info.format,
                                    info.dimension,
                                    res.cxxviii_placed_desc.as_ref().map(|raw| read32(raw, 36)),
                                )
                            {
                                return Err(
                                    "stencil SRV requires a single-sample typeless depth/stencil resource",
                                );
                            }
                        }
                        if !f32::from_bits(fields[3]).is_finite() || f32::from_bits(fields[3]) < 0.0
                        {
                            return Err("invalid SRV minimum LOD clamp");
                        }
                        // PHOENIX_V70_SRV_FMT42/26: see null-SRV whitelist above.
                        // PHOENIX_V77_SRV_FMT34: R16G16_FLOAT likewise.
                        if !matches!(
                            format,
                            2 | 3
                                | 4
                                | 10
                                | 11
                                | 12
                                | 13
                                | 14
                                | 16
                                | 17
                                | 18
                                | 21
                                | 24
                                | 25
                                | 26
                                | 28
                                | 29
                                | 30
                                | 31
                                | 32
                                | 34
                                | 35
                                | 36
                                | 37
                                | 38
                                | 41
                                | 42
                                | 43
                                | 49
                                | 50
                                | 51
                                | 52
                                | 54
                                | 56
                                | 57
                                | 58
                                | 59
                                | 61
                                | 62
                                | 63
                                | 64
                                | 65
                                | 67
                                | 71
                                | 87
                                | 91
                        ) && !stencil_plane
                        {
                            return Err("unsupported Texture2D SRV format");
                        }
                    }
                    ShaderResourceViewDesc {
                        format,
                        view_dimension,
                        most_detailed_mip: fields[0],
                        mip_levels: fields[1],
                    }
                };
                let mut graphics = state.graphics.lock().unwrap();
                if a.rdx == 0 {
                    graphics
                        .create_null_shader_resource_view(
                            srv_desc.view_dimension,
                            format,
                            CpuDescriptorHandle(a.r9),
                        )
                        .map_err(|_| "null SRV destination rejected")
                } else {
                    let res = o.0.get(&a.rdx).ok_or("unknown SRV resource")?;
                    let info = res
                        .resource
                        .as_ref()
                        .ok_or("SRV object is not a resource")?;
                    if info.device_ptr != a.rcx {
                        return Err("resource belongs to another device");
                    }
                    if info.dimension != ResourceDimension::Texture2D {
                        return Err("unsupported resource dimension");
                    }
                    graphics
                        .create_shader_resource_view(
                            res.handle,
                            &srv_desc,
                            CpuDescriptorHandle(a.r9),
                        )
                        .map_err(|error| {
                            if trace {
                                eprintln!("[CLI] CreateSrv graphics error: {error:?}");
                            }
                            "SRV format, mip range or destination rejected"
                        })
                }
            })();
            if trace || result.is_err() {
                eprintln!(
                    "[CXXXII] CreateSrv resource={:#x} desc={:#x} format={} dimension={} mapping={:#x} fields={fields:?} buffer_flags={buffer_flags:#x?} dest={:#x} heap_slot={slot:?} result={:?}",
                    a.rdx,
                    a.r8,
                    format,
                    dimension,
                    mapping,
                    a.r9,
                    result.as_ref().err().copied().unwrap_or("ok")
                );
            }
            // Publish the encoded console SRV record into the
            // destination slot's guest memory (see
            // `write_srv_guest_record` in views.rs); shapes without a
            // parser-proven encoding publish nothing.
            if result.is_ok() {
                write_srv_guest_record(state, m, a.r9, slot, "PHOENIX-SRV-RECORD-WRITE");
            }
            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateUav" => {
            let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();
            // The fifth Win64 argument carries the destination descriptor.
            let dest = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let destination = decode_uav_destination(&o, state, a.rcx, dest);
            let slot = destination.ok();
            let packed = std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some();
            let mut format = 0;
            let mut dimension = 0;
            let mut fields = [0u32; 9];
            let result = (|| -> Result<(), &'static str> {
                if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                    return Err("invalid device");
                }
                // The counter resource precedes the description in the
                // provider ABI. A null resource never names a counter.
                if a.r8 != 0 {
                    return Err("counter resources are unsupported");
                }
                if a.r9 == 0 {
                    return Err("UAV description is required");
                }
                // A null resource still needs a description to name the view
                // type; only the resource-backed path may omit it.
                if let Err(reason) = destination {
                    return Err(reason);
                }
                let mut header = [0u8; 8];
                m.read_bytes(a.r9, &mut header)
                    .map_err(|_| "unreadable UAV description header")?;
                format = read32(&header, 0);
                dimension = read32(&header, 4);
                if uav_union_words(dimension).is_none() {
                    return Err("unsupported UAV dimension");
                }
                fields = read_uav_fields(m, a.r9, dimension)
                    .map_err(|_| "unreadable UAV description union")?;
                if dimension == 2 && a.rdx != 0 && !packed && format == 41 && fields[2] == 0 {
                    return placed_r32f_1d_view(&o, state, m, a, dest, true);
                }
                if dimension == 8 && a.rdx != 0 && !packed
                    && (matches!(format, 0 | 10) || crate::graphics::tiled_view_block(format).is_some()) {
                    return placed_volume_view(&o, state, m, a, dest, format, Some(&fields));
                }
                if a.rdx == 0 {
                    // The zero-filled null policy mirrors the SRV experiment. A
                    // null resource never takes a resource-backed path, and the
                    // admission is gated on the explicit opt-in.
                    if experimental_zero_filled_null_uav(
                        std::env::var_os("XENORA_CXXXVI_NULL_HEADER").is_some(),
                        format,
                        dimension,
                        &fields,
                    ) {
                        state
                            .graphics
                            .lock()
                            .map_err(|_| "graphics lock unavailable")?
                            .create_null_unordered_access_view(
                                dimension,
                                format,
                                CpuDescriptorHandle(dest),
                            )
                            .map_err(|_| "null UAV destination rejected")?;
                        return Ok(());
                    }
                    match dimension {
                        // Texture2D, mip zero, no plane selection. The packed
                        // experimental encoding names Texture2D as value 3.
                        dim if dim == 4 || (dim == 3 && packed) => {
                            // PHOENIX_V77_NULL_UAV_FMT: any typed format the
                            // texture table names (run 55 batch formats).
                            if TextureFormat::from_dxgi(format).is_none() {
                                return Err("null Texture2D UAV requires a typed format");
                            }
                            if fields[2] != 0 {
                                return Err("null Texture2D UAV requires mip zero");
                            }
                            if fields[3] != 0 {
                                return Err("null Texture2D UAV requires plane zero");
                            }
                        }
                        // Structured buffer with a nonzero element count and stride.
                        1 => {
                            if format != 0 {
                                return Err("null Buffer UAV requires UNKNOWN format");
                            }
                            if fields[4] == 0 || fields[5] == 0 {
                                return Err("null Buffer UAV requires nonzero elements and stride");
                            }
                            if fields[6] != 0 || fields[7] != 0 {
                                return Err("null Buffer UAV requires zero counter offset");
                            }
                            if fields[8] != 0 {
                                return Err("null Buffer UAV requires zero flags");
                            }
                        }
                        _ => {
                            return Err(
                                "experimental null UAV dimension requires XENORA_CXXXVI_NULL_HEADER",
                            );
                        }
                    }
                    state
                        .graphics
                        .lock()
                        .map_err(|_| "graphics lock unavailable")?
                        .create_null_unordered_access_view(
                            dimension,
                            format,
                            CpuDescriptorHandle(dest),
                        )
                        .map_err(|_| "null UAV destination rejected")?;
                    return Ok(());
                }
                let res = o.0.get(&a.rdx).ok_or("unknown UAV resource")?;
                let info = res
                    .resource
                    .as_ref()
                    .ok_or("UAV object is not a resource")?;
                if info.device_ptr != a.rcx {
                    return Err("resource belongs to another device");
                }
                if info.flags & 4 == 0 {
                    return Err("resource was not created with ALLOW_UNORDERED_ACCESS");
                }
                let desc = match (dimension, info.dimension) {
                    (1, ResourceDimension::Buffer) => {
                        if fields[6] != 0 || fields[7] != 0 {
                            return Err("counter offset requires a counter resource");
                        }
                        // Phoenix CXLV: resource-backed raw buffer UAV.
                        if fields[8] == 1 {
                            if format != 39 {
                                return Err("raw UAV requires R32_TYPELESS");
                            }

                            if fields[5] != 0 {
                                return Err("raw UAV requires zero structure stride");
                            }

                            if fields[4] == 0 {
                                return Err("raw UAV requires nonzero elements");
                            }

                            let first = u64::from(fields[2]) | (u64::from(fields[3]) << 32);

                            let offset = first.checked_mul(4).ok_or("raw UAV offset overflow")?;

                            let count = fields[4];

                            let bytes = u64::from(count)
                                .checked_mul(4)
                                .ok_or("raw UAV size overflow")?;

                            let end = offset.checked_add(bytes).ok_or("raw UAV range overflow")?;

                            if end > info.bytes as u64 {
                                return Err("raw UAV exceeds resource");
                            }

                            state
                                .graphics
                                .lock()
                                .map_err(|_| "graphics lock unavailable")?
                                .create_raw_buffer_unordered_access_view(
                                    res.handle,
                                    offset,
                                    count,
                                    CpuDescriptorHandle(dest),
                                )
                                .map_err(|_| "raw UAV installation rejected")?;

                            if trace {
                                eprintln!(
                                    "[CXLV] RawUav resource={:?} offset={} count={} bytes={} dest={:#x}",
                                    res.handle, offset, count, bytes, dest
                                );
                            }

                            return Ok(());
                        }

                        if fields[8] != 0 {
                            return Err("buffer UAV flags are unsupported");
                        }
                        if fields[4] == 0 {
                            return Err("buffer UAV requires a nonzero element count");
                        }
                        if format != 0 {
                            if fields[5] != 0 {
                                return Err("typed buffer UAV requires zero structure stride");
                            }
                            let first = u64::from(fields[2]) | (u64::from(fields[3]) << 32);
                            return state.graphics.lock()
                                .map_err(|_| "graphics lock unavailable")?
                                .create_typed_buffer_uav(
                                    res.handle, format, first, fields[4], CpuDescriptorHandle(dest),
                                )
                                .map_err(|_| "typed buffer UAV format, range or destination rejected");
                        }
                        if fields[5] == 0 {
                            return Err("buffer UAV requires a nonzero structure stride");
                        } else {
                            UnorderedAccessViewDesc {
                                element_count: fields[4],
                                stride_bytes: fields[5],
                            }
                        }
                    }
                    (4, ResourceDimension::Texture2D) => UnorderedAccessViewDesc {
                        element_count: 1,
                        stride_bytes: 4,
                    },
                    (3, ResourceDimension::Texture2D)
                        if std::env::var_os("XENORA_CXXXII_PACKED_SRV_LAYOUT").is_some() =>
                    {
                        UnorderedAccessViewDesc {
                            element_count: 1,
                            stride_bytes: 4,
                        }
                    }
                    (1, _) => return Err("buffer UAV requires a buffer resource"),
                    (_, ResourceDimension::Texture2D) => {
                        return Err("unsupported Texture2D UAV dimension");
                    }
                    _ => return Err("unsupported UAV resource dimension"),
                };
                state
                    .graphics
                    .lock()
                    .map_err(|_| "graphics lock unavailable")?
                    .create_unordered_access_view(res.handle, &desc, CpuDescriptorHandle(dest))
                    .map_err(|_| "UAV range or destination rejected")?;
                Ok(())
            })();
            if trace || result.is_err() {
                eprintln!(
                    "[CXL] CreateUav resource={:#x} counter={:#x} desc={:#x} dest={:#x} format={} dimension={} words={:?} slot={slot:?} result={:?}",
                    a.rdx,
                    a.r8,
                    a.r9,
                    dest,
                    format,
                    dimension,
                    &fields[..],
                    result.as_ref().err().copied().unwrap_or("ok")
                );
            }
            result.map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateSampler" => {
            if a.rdx == 0 {
                return Err(FAULT);
            }
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            let mut raw = [0u8; 52];
            m.read_bytes(a.rdx, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            let desc = SamplerDesc {
                filter: read32(&raw, 0),
                address_u: read32(&raw, 4),
                address_v: read32(&raw, 8),
                address_w: read32(&raw, 12),
                mip_lod_bias: f32::from_bits(read32(&raw, 16)),
                min_lod: f32::from_bits(read32(&raw, 44)),
                max_lod: f32::from_bits(read32(&raw, 48)),
                border_color: [
                    f32::from_bits(read32(&raw, 28)),
                    f32::from_bits(read32(&raw, 32)),
                    f32::from_bits(read32(&raw, 36)),
                    f32::from_bits(read32(&raw, 40)),
                ],
                max_aniso_ratio_log2: 0,
            };
            state
                .graphics
                .lock()
                .unwrap()
                .create_sampler(&desc, CpuDescriptorHandle(a.r8))
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "CopyDescriptorsSimple" => {
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static CDS_TRACE: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CDS_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!(
                        "[PHOENIX-CDS-RAW] dst_raw={:#x} src_raw={:#x} count={}",
                        a.r8, a.r9, a.rdx
                    );
                }
            }
            let ty = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
            let count = a.rdx as u32;
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            if matches!(ty, 0 | 1) {
                let (dst_h, dst_i) = decode_view_heap_slot(&o, state, a.rcx, a.r8).ok_or(FAULT)?;
                let (src_h, src_i) = decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or(FAULT)?;
                let mut g = state.graphics.lock().unwrap();
                // Heap-kind separation at the COM surface: the declared
                // type must name both heaps' actual kind, so a sampler
                // record can never be copied into a view heap (or the
                // reverse) under a mismatched type word.
                if g.descriptor_heap_info(dst_h).map_err(|_| FAULT)?.0 != ty
                    || g.descriptor_heap_info(src_h).map_err(|_| FAULT)?.0 != ty
                {
                    return Err(FAULT);
                }
                g.copy_descriptors(dst_h, dst_i, src_h, src_i, count)
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            if matches!(ty, 2 | 3) {
                if count == 0 {
                    return Ok(0);
                }
                let (dst_hp, dst_i) = rtv_slot(&o, a.r8).ok_or(FAULT)?;
                let (src_hp, src_i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
                let cnt = count as usize;
                let (src_slice, src_views) = {
                    let sh = o.0.get(&src_hp).ok_or(FAULT)?;
                    let sr = sh.rtv.as_ref().ok_or(FAULT)?;
                    if sh.parent != Some(a.rcx)
                        || sr.heap_type != ty
                        || src_i
                            .checked_add(cnt)
                            .is_none_or(|end| end > sr.slots.len())
                    {
                        return Err(FAULT);
                    }
                    (
                        sr.slots[src_i..src_i + cnt].to_vec(),
                        if ty == 3 {
                            sr.dsv_views
                                .get(src_i..src_i + cnt)
                                .ok_or(FAULT)?
                                .to_vec()
                        } else {
                            Vec::new()
                        },
                    )
                };
                let dh = o.0.get_mut(&dst_hp).ok_or(FAULT)?;
                if dh.parent != Some(a.rcx) {
                    return Err(FAULT);
                }
                let dr = dh.rtv.as_mut().ok_or(FAULT)?;
                if dr.heap_type != ty
                    || dst_i
                        .checked_add(cnt)
                        .is_none_or(|end| end > dr.slots.len())
                    || (ty == 3 && dr.dsv_views.get(dst_i..dst_i + cnt).is_none())
                {
                    return Err(FAULT);
                }
                dr.slots[dst_i..dst_i + cnt].copy_from_slice(&src_slice);
                if ty == 3 {
                    dr.dsv_views
                        .get_mut(dst_i..dst_i + cnt)
                        .ok_or(FAULT)?
                        .copy_from_slice(&src_views);
                }
                return Ok(0);
            }
            Err(FAULT)
        }
        "CopyDescriptors" => {
            let num_src = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32 as usize;
            let src_starts_ptr = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let src_sizes_ptr = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            let ty = a.get(7, m).map_err(ExitReason::MemoryFault)? as u32;
            let num_dst = a.rdx as u32 as usize;
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                static CD_TRACE: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                if CD_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                    eprintln!(
                        "[PHOENIX-CD-RAW] ty={ty} num_dst={num_dst} num_src={num_src} dst_starts={:#x} src_starts={:#x} dst_sizes={:#x} src_sizes={:#x}",
                        a.r8, src_starts_ptr, a.r9, src_sizes_ptr
                    );
                }
            }
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device)
                || !matches!(ty, 0 | 1 | 2 | 3)
            {
                return Err(FAULT);
            }
            if num_dst == 0
                || num_src == 0
                || num_dst > 16
                || num_src > 16
                || a.r8 == 0
                || src_starts_ptr == 0
            {
                return Err(FAULT);
            }
            if matches!(ty, 2 | 3) {
                // RTV/DSV heaps carry descriptor identity as a per-slot
                // (resource pointer, graphics handle) pair plus, for DSV
                // slots, the recorded view metadata. Copy those tuples
                // verbatim — never re-derive a descriptor from the
                // destination slot index — exactly as the ty 2|3 arm of
                // CopyDescriptorsSimple does. Every source is validated
                // and snapshotted before any destination validation or
                // write, so a bad range writes nothing and overlapping
                // ranges observe the pre-copy contents.
                let mut dst_slots = Vec::new();
                let mut src_slots = Vec::new();
                for (starts, sizes, count, into) in [
                    (a.r8, a.r9, num_dst, &mut dst_slots),
                    (src_starts_ptr, src_sizes_ptr, num_src, &mut src_slots),
                ] {
                    for i in 0..count {
                        let start = m
                            .read_u64(starts + i as u64 * 8)
                            .map_err(ExitReason::MemoryFault)?;
                        let cnt = if sizes == 0 {
                            1
                        } else {
                            m.read_u32(sizes + i as u64 * 4)
                                .map_err(ExitReason::MemoryFault)?
                        };
                        if cnt > 64 {
                            return Err(FAULT);
                        }
                        let (hp, base_idx) = rtv_slot(&o, start).ok_or(FAULT)?;
                        for j in 0..cnt {
                            into.push((hp, base_idx + j as usize));
                        }
                    }
                }
                if dst_slots.len() != src_slots.len() {
                    return Err(FAULT);
                }
                let mut copied = Vec::with_capacity(src_slots.len());
                for (hp, i) in &src_slots {
                    let heap =
                        o.0.get(hp)
                            .filter(|x| x.parent == Some(a.rcx))
                            .ok_or(FAULT)?;
                    let r = heap
                        .rtv
                        .as_ref()
                        .filter(|r| r.heap_type == ty)
                        .ok_or(FAULT)?;
                    copied.push((
                        r.slots.get(*i).ok_or(FAULT)?.clone(),
                        if ty == 3 {
                            r.dsv_views.get(*i).copied().ok_or(FAULT)?
                        } else {
                            None
                        },
                    ));
                }
                for (hp, i) in &dst_slots {
                    let heap =
                        o.0.get(hp)
                            .filter(|x| x.parent == Some(a.rcx))
                            .ok_or(FAULT)?;
                    let r = heap
                        .rtv
                        .as_ref()
                        .filter(|r| r.heap_type == ty)
                        .ok_or(FAULT)?;
                    if *i >= r.slots.len() || (ty == 3 && r.dsv_views.get(*i).is_none()) {
                        return Err(FAULT);
                    }
                }
                for ((hp, i), (slot, view)) in dst_slots.into_iter().zip(copied) {
                    let dr = o.0.get_mut(&hp).ok_or(FAULT)?.rtv.as_mut().ok_or(FAULT)?;
                    dr.slots[i] = slot;
                    if ty == 3 {
                        *dr.dsv_views.get_mut(i).ok_or(FAULT)? = view;
                    }
                }
                return Ok(0);
            }
            let mut dst_slots = Vec::new();
            for i in 0..num_dst {
                let start = m
                    .read_u64(a.r8 + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let cnt = if a.r9 == 0 {
                    1
                } else {
                    m.read_u32(a.r9 + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?
                };
                if cnt > 64 {
                    return Err(FAULT);
                }
                let (hp, base_idx) = decode_view_heap_slot(&o, state, a.rcx, start).ok_or(FAULT)?;
                for j in 0..cnt {
                    dst_slots.push((hp, base_idx + j));
                }
            }
            let mut src_slots = Vec::new();
            for i in 0..num_src {
                let start = m
                    .read_u64(src_starts_ptr + i as u64 * 8)
                    .map_err(ExitReason::MemoryFault)?;
                let cnt = if src_sizes_ptr == 0 {
                    1
                } else {
                    m.read_u32(src_sizes_ptr + i as u64 * 4)
                        .map_err(ExitReason::MemoryFault)?
                };
                if cnt > 64 {
                    return Err(FAULT);
                }
                let (hp, base_idx) = decode_view_heap_slot(&o, state, a.rcx, start).ok_or(FAULT)?;
                for j in 0..cnt {
                    src_slots.push((hp, base_idx + j));
                }
            }
            if dst_slots.len() != src_slots.len() {
                return Err(FAULT);
            }
            let mut g = state.graphics.lock().unwrap();
            // Heap-kind separation at the COM surface: the declared type
            // must name every heap's actual kind, so sampler records are
            // never copied into view heaps (or the reverse) under a
            // mismatched type word.
            for (dh, _) in &dst_slots {
                if g.descriptor_heap_info(*dh).map_err(|_| FAULT)?.0 != ty {
                    return Err(FAULT);
                }
            }
            for (sh, _) in &src_slots {
                if g.descriptor_heap_info(*sh).map_err(|_| FAULT)?.0 != ty {
                    return Err(FAULT);
                }
            }
            // Materialise every resolved source descriptor and write the
            // batch only after all pairs validate (see
            // `copy_descriptors_multi`): a descriptor copied from a CPU
            // heap into a shader-visible heap keeps its identity, and a
            // rejected or overlapping batch never observes or leaves
            // partially copied slots.
            let copies: Vec<(crate::graphics::GraphicsHandle, u32, crate::graphics::GraphicsHandle, u32)> =
                dst_slots
                    .into_iter()
                    .zip(src_slots)
                    .map(|((dh, di), (sh, si))| (dh, di, sh, si))
                    .collect();
            g.copy_descriptors_multi(&copies).map_err(|_| FAULT)?;
            Ok(0)
        }
        "CreateRtv" => {
            let (hp, i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(a.rcx) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) {
                return Err(FAULT);
            }
            if a.rdx == 0 {
                // A null render target still requires an explicit view
                // description. It owns no resource and later binds/clears as a
                // null slot.
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let mut view = [0u8; 12];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let mip = read32(&view, 8);
                if !known_view_format(format) || dimension != 4 || mip != 0 {
                    return Err(FAULT);
                }
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] =
                    Some((0, GraphicsHandle::NULL));
                return Ok(0);
            }
            let res = o.0.get(&a.rdx).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Texture2D
                || (info.flags & 1 == 0 && info.initial_state != 4)
            {
                return Err(FAULT);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
                && matches!(info.format, 65 | 87)
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if a.r8 != 0 {
                    let mut v = [0u8; 12];
                    m.read_bytes(a.r8, &mut v)
                        .map_err(ExitReason::MemoryFault)?;
                    if read32(&v, 0) != info.format
                        || read32(&v, 4) != 4
                        || v[8..].iter().any(|&b| b != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let h = res.handle;
                let dev =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_validate_single_attachment(dev, h, false, info.format)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, h));
                return Ok(0);
            }
            // V18: MSAA views retain the existing native placement identity.
            if let Some(raw) = res
                .cxxviii_placed_desc
                .as_ref()
                .filter(|r| read32(*r, 36) > 1)
            {
                let depth = false;
                let format = if depth { 20 } else { 28 };
                let dimension = if depth { 5 } else { 6 };
                let samples = read32(raw, 36);
                if read16(raw, 28) != 1
                    || read16(raw, 30) != 1
                    || samples != 4
                    || info.format != (if depth { 19 } else { 28 })
                {
                    return Err(FAULT);
                }
                if a.r8 != 0 {
                    let mut view = [0u8; 16];
                    let len = if depth { 16 } else { 12 };
                    m.read_bytes(a.r8, &mut view[..len])
                        .map_err(ExitReason::MemoryFault)?;
                    eprintln!(
                        "[PHOENIX-V18-ATTACHMENT] kind=CreateRtv format={} dimension={} flags_or_unused={} union={}",
                        read32(&view, 0),
                        read32(&view, 4),
                        read32(&view, 8),
                        read32(&view, 12)
                    );
                    // Read-only depth/stencil views are not a writable view.
                    if read32(&view, 0) != format
                        || read32(&view, 4) != dimension
                        || (depth && read32(&view, 8) != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let handle = res.handle;
                let device =
                    o.0.get(&a.rcx)
                        .filter(|d| d.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_validate_attachment(device, handle, depth, format)
                    .map_err(|_| FAULT)?;
                o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
                eprintln!(
                    "[PHOENIX-V18-ATTACHMENT] kind=CreateRtv resource={:#x} samples={samples} dest={:#x} result=ok",
                    a.rdx, a.r9
                );
                return Ok(0);
            }
            if a.r8 != 0 {
                let mut view = [0u8; 12];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let mip = read32(&view, 8);
                if format != info.format || dimension != 4 || mip >= u32::from(info.mip_levels) {
                    return Err(FAULT);
                }
            }
            let handle = res.handle;
            o.0.get_mut(&hp).unwrap().rtv.as_mut().unwrap().slots[i] = Some((a.rdx, handle));
            Ok(0)
        }
        "CreateDsv" => {
            if !o.0.get(&a.rcx).is_some_and(|x| x.kind == Kind::Device) {
                return Err(FAULT);
            }
            let (hp, i) = rtv_slot(&o, a.r9).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(a.rcx) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 3) {
                return Err(FAULT);
            }
            if a.rdx == 0 {
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let mut view = [0u8; 16];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let flags = read32(&view, 8);
                let mip = read32(&view, 12);
                if !known_view_format(format) || dimension != 3 || flags & !3 != 0 || mip != 0 {
                    return Err(FAULT);
                }
                let r = o.0.get_mut(&hp).ok_or(FAULT)?.rtv.as_mut().ok_or(FAULT)?;
                r.slots[i] = Some((0, GraphicsHandle::NULL));
                *r.dsv_views.get_mut(i).ok_or(FAULT)? = Some(DsvViewMeta {
                    format,
                    flags,
                    mip_slice: mip,
                });
                return Ok(0);
            }
            let res = o.0.get(&a.rdx).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Texture2D
                || info.flags & 2 == 0
            {
                return Err(FAULT);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
                && matches!(info.format, 19 | 20)
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                let mut meta = DsvViewMeta {
                    format: 20,
                    flags: 0,
                    mip_slice: 0,
                };
                if a.r8 != 0 {
                    let mut v = [0u8; 16];
                    m.read_bytes(a.r8, &mut v)
                        .map_err(ExitReason::MemoryFault)?;
                    meta = DsvViewMeta {
                        format: read32(&v, 0),
                        flags: read32(&v, 8),
                        mip_slice: read32(&v, 12),
                    };
                    if !v368_typeless_dsv_view_accepted(
                        read32(&v, 0),
                        read32(&v, 4),
                        read32(&v, 8),
                        read32(&v, 12),
                        u32::from(info.mip_levels),
                    ) {
                        eprintln!(
                            "[PHOENIX-V77-D-DSV] rejected typeless depth view format={} dimension={} flags={} mip_slice={} resource_format={} mip_levels={}",
                            read32(&v, 0),
                            read32(&v, 4),
                            read32(&v, 8),
                            read32(&v, 12),
                            info.format,
                            info.mip_levels
                        );
                        return Err(FAULT);
                    }
                }
                let h = res.handle;
                let dev =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_validate_single_attachment(dev, h, true, 20)
                    .map_err(|_| FAULT)?;
                let r = o.0.get_mut(&hp).ok_or(FAULT)?.rtv.as_mut().ok_or(FAULT)?;
                r.slots[i] = Some((a.rdx, h));
                *r.dsv_views.get_mut(i).ok_or(FAULT)? = Some(meta);
                return Ok(0);
            }
            // V18: MSAA views retain the existing native placement identity.
            if let Some(raw) = res
                .cxxviii_placed_desc
                .as_ref()
                .filter(|r| read32(*r, 36) > 1)
            {
                let depth = true;
                let format = if depth { 20 } else { 28 };
                let dimension = if depth { 5 } else { 6 };
                let samples = read32(raw, 36);
                if read16(raw, 28) != 1
                    || read16(raw, 30) != 1
                    || samples != 4
                    || info.format != (if depth { 19 } else { 28 })
                {
                    return Err(FAULT);
                }
                let mut meta = DsvViewMeta {
                    format,
                    flags: 0,
                    mip_slice: 0,
                };
                if a.r8 != 0 {
                    let mut view = [0u8; 16];
                    let len = if depth { 16 } else { 12 };
                    m.read_bytes(a.r8, &mut view[..len])
                        .map_err(ExitReason::MemoryFault)?;
                    meta.flags = read32(&view, 8);
                    eprintln!(
                        "[PHOENIX-V18-ATTACHMENT] kind=CreateDsv format={} dimension={} flags_or_unused={} union={}",
                        read32(&view, 0),
                        read32(&view, 4),
                        read32(&view, 8),
                        read32(&view, 12)
                    );
                    // Read-only depth/stencil views are not a writable view.
                    if read32(&view, 0) != format
                        || read32(&view, 4) != dimension
                        || (depth && read32(&view, 8) != 0)
                    {
                        return Err(FAULT);
                    }
                }
                let handle = res.handle;
                let device =
                    o.0.get(&a.rcx)
                        .filter(|d| d.kind == Kind::Device)
                        .ok_or(FAULT)?
                        .handle;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_validate_attachment(device, handle, depth, format)
                    .map_err(|_| FAULT)?;
                let r = o.0.get_mut(&hp).ok_or(FAULT)?.rtv.as_mut().ok_or(FAULT)?;
                r.slots[i] = Some((a.rdx, handle));
                *r.dsv_views.get_mut(i).ok_or(FAULT)? = Some(meta);
                eprintln!(
                    "[PHOENIX-V18-ATTACHMENT] kind=CreateDsv resource={:#x} samples={samples} dest={:#x} result=ok",
                    a.rdx, a.r9
                );
                return Ok(0);
            }
            let mut meta = DsvViewMeta {
                format: info.format,
                flags: 0,
                mip_slice: 0,
            };
            if a.r8 != 0 {
                let mut view = [0u8; 16];
                m.read_bytes(a.r8, &mut view)
                    .map_err(ExitReason::MemoryFault)?;
                let format = read32(&view, 0);
                let dimension = read32(&view, 4);
                let flags = read32(&view, 8);
                let mip = read32(&view, 12);
                // Typeless depth family (Microsoft Learn, DXGI_FORMAT /
                // D3D12_DEPTH_STENCIL_VIEW_DESC): an R32G8X24_TYPELESS
                // (19) or D32_FLOAT_S8X24_UINT (20) Texture2D admits the
                // typed DSV formats 20 (depth+stencil) and 40
                // (D32_FLOAT, depth only). READ_ONLY_STENCIL requires the
                // stencil-carrying format 20. Typeless formats (19/21/22)
                // are never admitted as DSV formats.
                let typeless_depth_compat = matches!(info.format, 19 | 20)
                    && matches!(format, 20 | 40)
                    && !(format == 40 && flags & 2 != 0);
                if (format != info.format && !typeless_depth_compat)
                    || dimension != 3
                    || flags & !3 != 0
                    || mip >= u32::from(info.mip_levels)
                {
                    return Err(FAULT);
                }
                meta = DsvViewMeta {
                    format,
                    flags,
                    mip_slice: mip,
                };
            }
            let handle = res.handle;
            let r = o.0.get_mut(&hp).ok_or(FAULT)?.rtv.as_mut().ok_or(FAULT)?;
            r.slots[i] = Some((a.rdx, handle));
            *r.dsv_views.get_mut(i).ok_or(FAULT)? = Some(meta);
            Ok(0)
        }
        "ListClearDsv" => {
            let depth = f32::from_bits(a.r9 as u32);
            let num_rects = a.get(5, m).map_err(ExitReason::MemoryFault)? as u32;
            let clear_flags = a.r8 as u32;
            if clear_flags == 0
                || clear_flags & !3 != 0
                || !depth.is_finite()
                || !(0.0..=1.0).contains(&depth)
                || num_rects != 0
            {
                return Err(FAULT);
            }
            let device = list_device(&o, a.rcx).ok_or(FAULT)?;
            let (hp, i) = rtv_slot(&o, a.rdx).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(device) || heap.rtv.as_ref().is_none_or(|r| r.heap_type != 3) {
                return Err(FAULT);
            }
            let (ptr, handle) = heap.rtv.as_ref().unwrap().slots[i].ok_or(FAULT)?;
            if ptr == 0 {
                // Clearing a null depth view has no effect.
                return Ok(0);
            }
            let res = o.0.get(&ptr).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if res.handle != handle || info.device_ptr != device {
                return Err(FAULT);
            }
            // Read-only semantics are preserved per slot: clearing a plane
            // the view declared read-only is refused, never silently
            // performed as a writable clear.
            let meta = heap
                .rtv
                .as_ref()
                .unwrap()
                .dsv_views
                .get(i)
                .copied()
                .flatten();
            if let Some(meta) = meta {
                if (clear_flags & 1 != 0 && meta.flags & 1 != 0)
                    || (clear_flags & 2 != 0 && meta.flags & 2 != 0)
                {
                    return Err(FAULT);
                }
            }
            if res.cxxviii_placed_desc.as_ref().is_some_and(|r| {
                read32(r, 36) > 1
                    || (std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS")
                        .is_some_and(|v| v == "1")
                        && matches!(info.format, 19 | 20)
                        && read32(r, 36) == 1)
            }) {
                let list =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let stencil = a.get(4, m).map_err(ExitReason::MemoryFault)? as u8;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v18_cmd_clear_depth(list.handle, handle, clear_flags, depth, stencil)
                    .map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        "ListClearRtv" => {
            if a.r9 as u32 != 0 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let device = list_device(&o, a.rcx).ok_or(FAULT)?;
            let (hp, i) = rtv_slot(&o, a.rdx).ok_or(FAULT)?;
            let heap = o.0.get(&hp).ok_or(FAULT)?;
            if heap.parent != Some(device) {
                return Err(FAULT);
            }
            let (ptr, handle) = heap.rtv.as_ref().ok_or(FAULT)?.slots[i].ok_or(FAULT)?;
            if ptr == 0 {
                // Clearing a null render target has no effect.
                return Ok(0);
            }
            let res = o.0.get(&ptr).ok_or(FAULT)?;
            let info = res.resource.as_ref().ok_or(FAULT)?;
            if res.handle != handle || info.device_ptr != device {
                return Err(FAULT);
            }
            let mut raw = [0u8; 16];
            m.read_bytes(a.r8, &mut raw)
                .map_err(ExitReason::MemoryFault)?;
            if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                && info.format == 65
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) || info.flags & 1 == 0 {
                    return Err(FAULT);
                }
                let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                if color.iter().any(|f| !f.is_finite()) {
                    return Err(FAULT);
                }
                let alpha = (color[3].clamp(0., 1.) * 255.).round() as u8;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v369_record_alpha_clear(list.handle, handle, alpha)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.9-A8-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            if std::env::var_os("XENORA_PHOENIX_V36_9_A8").is_some_and(|v| v == "1")
                && info.format == 87
                && res
                    .cxxviii_placed_desc
                    .as_ref()
                    .is_some_and(|r| read32(r, 36) == 1)
            {
                if heap.rtv.as_ref().is_none_or(|r| r.heap_type != 2) || info.flags & 1 == 0 {
                    return Err(FAULT);
                }
                let color: [f32; 4] = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                if color.iter().any(|f| !f.is_finite()) {
                    return Err(FAULT);
                }
                let rgba = color.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v370_record_bgra_clear(list.handle, handle, rgba)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V37.0-BGRA-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            if info.format != 28
                && info.flags & 1 != 0
                && std::env::var_os("XENORA_PHOENIX_V36_6_FORMATS").is_some_and(|v| v == "1")
                && crate::graphics_pipeline::phoenix_v36_6_color_bpp(info.format).is_some()
            {
                let color = std::array::from_fn(|i| f32::from_bits(read32(&raw, i * 4)));
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v36_6_record_color_clear(list.handle, handle, color)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.6-CLEAR-REJECT] {e:?}");
                        FAULT
                    })?;
                return Ok(0);
            }
            let mut color = [0u8; 4];
            for (i, x) in color.iter_mut().enumerate() {
                let f = f32::from_bits(read32(&raw, i * 4));
                if !f.is_finite() {
                    return Err(FAULT);
                }
                *x = (f.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_clear_render_target(list.handle, handle, color)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ResourceGpuVa" => {
            let info =
                o.0.get(&a.rcx)
                    .and_then(|x| x.resource.as_ref())
                    .ok_or(FAULT)?;
            // Upload-backed buffers only. This bounded ABI uses the existing
            // guest backing address as its opaque GPU address, not a host VA.
            Ok(info.upload.unwrap_or(0))
        }
        "ListVertexBuffers" => {
            // IASetVertexBuffers(StartSlot, NumViews, pViews): StartSlot
            // 0..=15 and NumViews 0..=16 with StartSlot + NumViews <= 16
            // are all legal D3D12 shapes, and a view with
            // BufferLocation == 0 unbinds (clears) its slot. Admission
            // below accepts that whole window for validation, but the
            // recording/execution model holds exactly one slot-0 vertex
            // buffer (`GraphicsCommand::SetVertexBuffer` carries no slot
            // and there is no clear variant), so only a slot-0 bind can be
            // recorded. Null views and views for slots above 0 fail
            // closed with a diagnostic instead of being dropped silently.
            let start = a.rdx as u32;
            let count = a.r8 as u32;
            if start > 15 || count > 16 || start + count > 16 {
                eprintln!(
                    "[vertexbuf] reject start_slot={start} count={count} reason=start+count exceeds the 16 input slots"
                );
                return Err(FAULT);
            }
            if count == 0 {
                return Ok(0);
            }
            if a.r9 == 0 {
                eprintln!(
                    "[vertexbuf] reject start_slot={start} count={count} reason=null pViews with nonzero count"
                );
                return Err(FAULT);
            }
            let Some(device) = list_device(&o, a.rcx) else {
                eprintln!(
                    "[vertexbuf] reject start_slot={start} count={count} list={:#x} reason=list has no device",
                    a.rcx
                );
                return Err(FAULT);
            };
            let Some(list) = o.0.get(&a.rcx) else {
                eprintln!(
                    "[vertexbuf] reject start_slot={start} count={count} list={:#x} reason=unknown list object",
                    a.rcx
                );
                return Err(FAULT);
            };
            let list_handle = list.handle;
            // Validate every view before recording any of them, so a batch
            // that will fault does not leave a partially recorded slot-0
            // bind behind except where the multi-slot log below records
            // slot 0 deliberately before failing closed.
            // Entries: (slot, resource, offset, stride, addr, size, backing).
            let mut resolved: Vec<(u32, GraphicsHandle, usize, usize, u64, usize, &'static str)> =
                Vec::new();
            for index in 0..count {
                let slot = start + index;
                let Some(view_addr) = a.r9.checked_add(u64::from(index) * 16) else {
                    eprintln!(
                        "[vertexbuf] reject slot={slot} index={index} views={:#x} reason=view address overflow",
                        a.r9
                    );
                    return Err(FAULT);
                };
                let mut v = [0u8; 16];
                if let Err(error) = m.read_bytes(view_addr, &mut v) {
                    eprintln!(
                        "[vertexbuf] reject slot={slot} index={index} views={:#x} view_addr={view_addr:#x} reason=unreadable vertex buffer view",
                        a.r9
                    );
                    return Err(ExitReason::MemoryFault(error));
                }
                let addr = read64(&v, 0);
                let size = read32(&v, 8) as usize;
                let stride = read32(&v, 12) as usize;
                if addr == 0 {
                    eprintln!(
                        "[vertexbuf-clear-unsupported] slot={slot} index={index} addr=0 size={size} stride={stride} reason=null view clears the slot but no clear recording variant exists"
                    );
                    return Err(FAULT);
                }
                if size == 0 {
                    eprintln!(
                        "[vertexbuf] reject slot={slot} index={index} addr={addr:#x} size=0 stride={stride} reason=zero-size view"
                    );
                    return Err(FAULT);
                }
                // Stride 0 is recorded as-is (the recording call accepts
                // offset + 0); any other stride must lie in [16, size],
                // as before. Strides 1..16 and strides past the view are
                // rejected here rather than recorded for a later draw to
                // refuse opaquely.
                if stride != 0 && !(16..=size).contains(&stride) {
                    eprintln!(
                        "[vertexbuf] reject slot={slot} index={index} addr={addr:#x} size={size} stride={stride} reason=stride outside [16, size] and not 0"
                    );
                    return Err(FAULT);
                }
                match resolve_vertex_buffer_view(&o, device, addr, size) {
                    Ok((handle, offset, backing)) => {
                        resolved.push((slot, handle, offset, stride, addr, size, backing));
                    }
                    Err(reason) => {
                        eprintln!(
                            "[vertexbuf] reject slot={slot} index={index} addr={addr:#x} size={size} stride={stride} reason=resolve failed: {reason:?}"
                        );
                        return Err(FAULT);
                    }
                }
            }
            let slot0 = resolved.iter().find(|entry| entry.0 == 0);
            if let Some(multislot) = resolved.iter().find(|entry| entry.0 > 0) {
                let mut slot0_recorded = false;
                if let Some(entry) = slot0 {
                    match state
                        .graphics
                        .lock()
                        .unwrap()
                        .cmd_set_vertex_buffer(list_handle, entry.1, entry.2, entry.3)
                    {
                        Ok(()) => slot0_recorded = true,
                        Err(error) => {
                            eprintln!(
                                "[vertexbuf] slot=0 addr={:#x} size={} stride={} backing={} reason=recording rejected: {error:?}",
                                entry.4, entry.5, entry.3, entry.6
                            );
                        }
                    }
                }
                eprintln!(
                    "[vertexbuf-multislot] slot={} addr={:#x} size={} stride={} backing={} recorded=unsupported start_slot={start} count={count} slot0_recorded={slot0_recorded}",
                    multislot.0, multislot.4, multislot.5, multislot.3, multislot.6
                );
                return Err(FAULT);
            }
            let Some(entry) = slot0 else {
                eprintln!(
                    "[vertexbuf] reject start_slot={start} count={count} reason=no slot-0 view in a validated batch"
                );
                return Err(FAULT);
            };
            if let Err(error) = state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_vertex_buffer(list_handle, entry.1, entry.2, entry.3)
            {
                eprintln!(
                    "[vertexbuf] reject slot=0 addr={:#x} size={} stride={} backing={} reason=recording rejected: {error:?}",
                    entry.4, entry.5, entry.3, entry.6
                );
                return Err(FAULT);
            }
            Ok(0)
        }
        "ListViewport" => {
            if a.rdx as u32 != 1 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let mut v = [0u8; 24];
            m.read_bytes(a.r8, &mut v)
                .map_err(ExitReason::MemoryFault)?;
            let f = |i: usize| f32::from_bits(read32(&v, i * 4));
            let (w, h) = (f(2), f(3));
            if f(0) != 0.0
                || f(1) != 0.0
                || f(4) != 0.0
                || f(5) != 1.0
                || !(1.0..=4096.0).contains(&w)
                || !(1.0..=4096.0).contains(&h)
                || w.fract() != 0.0
                || h.fract() != 0.0
            {
                return Err(FAULT);
            }
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_viewport(list.handle, w as usize, h as usize)
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListScissor" => {
            if a.rdx as u32 != 1 {
                return Err(FAULT);
            }
            let list =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::List)
                    .ok_or(FAULT)?;
            let mut v = [0u8; 16];
            m.read_bytes(a.r8, &mut v)
                .map_err(ExitReason::MemoryFault)?;
            state
                .graphics
                .lock()
                .unwrap()
                .cmd_set_scissor_rect(
                    list.handle,
                    read32(&v, 0) as i32,
                    read32(&v, 4) as i32,
                    read32(&v, 8) as i32,
                    read32(&v, 12) as i32,
                )
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

