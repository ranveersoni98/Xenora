/// UTF-16 units of the WinRT buffer runtime class name, without a
/// terminator. Fixed storage keeps class-name queries allocation-free.
fn buffer_class_name_units() -> ([u16; 28], usize) {
    const NAME: &[u8] = b"Windows.Storage.Streams.Buffer";
    let mut units = [0u16; 28];
    for (unit, byte) in units.iter_mut().zip(NAME) {
        *unit = u16::from(*byte);
    }
    (units, NAME.len())
}

fn query_interface(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Outcome<u64> {
    if args.r8 == 0 {
        return Ok(E_POINTER as u32 as u64);
    }
    memory.write_u64(args.r8, 0).map_err(fault)?;
    let iid = read_guid(memory, args.rdx)?;
    let Some(pointer) = interface_pointer(state, memory, args.rcx, &iid)? else {
        return Ok(E_NOINTERFACE as u32 as u64);
    };
    if pointer == 0 {
        return Ok(E_OUTOFMEMORY as u32 as u64);
    }
    let mut ext = ext(state);
    let object = canonical_object_mut(&mut ext, args.rcx)?;
    object.references = object
        .references
        .checked_add(1)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    drop(ext);
    memory.write_u64(args.r8, pointer).map_err(fault)?;
    Ok(0)
}

fn stream_args(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
    write: bool,
) -> Outcome<u64> {
    // One extension lock covers the read-only check, the object lookup and
    // the stream fields; it is never taken twice on this path.
    let mut ext = ext(state);
    if write
        && canonical_address(&ext, args.rcx)
            .ok()
            .is_some_and(|p| ext.readonly202.contains(&p))
    {
        return Ok(0x80030005);
    }
    let (buffer, count, transferred) = (args.rdx, args.r8 as u32, args.r9);
    if count != 0 && buffer == 0 {
        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
    }
    let object = object_mut(&mut ext, args.rcx)?;
    let Data::Stream {
        base,
        capacity,
        size,
        position,
        ..
    } = &mut object.data
    else {
        return Ok(E_INVALIDARG as u32 as u64);
    };
    if transferred != 0 {
        memory.check_write(transferred, 4).map_err(fault)?;
    }
    // A zero-byte transfer cannot grow the backing store or move the cursor.
    if count == 0 || (!write && *position >= *size) {
        if transferred != 0 {
            memory.write_u32(transferred, 0).map_err(fault)?;
        }
        return Ok(0);
    }
    if write && !memory.can_read(buffer, count as usize) {
        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
    }
    let count = count as u64;
    let actual = if write {
        let end = match position.checked_add(count) {
            Some(end) => end,
            None => return Ok(E_INVALIDARG as u32 as u64),
        };
        if end > *capacity as u64 {
            let Some(grown) = end
                .checked_next_power_of_two()
                .and_then(|value| usize::try_from(value.max(256)).ok())
            else {
                return Ok(E_OUTOFMEMORY as u32 as u64);
            };
            match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
                Ok(new_base) => {
                    *base = new_base;
                    *capacity = grown;
                }
                Err(_) => return Ok(E_OUTOFMEMORY as u32 as u64),
            }
        }
        if !transfer_bytes(memory, buffer, *base + *position, count as usize) {
            return Ok(STG_E_INVALIDPOINTER as u32 as u64);
        }
        *position = end;
        *size = (*size).max(end);
        count
    } else {
        let available = size.saturating_sub(*position).min(count);
        if !transfer_bytes(memory, *base + *position, buffer, available as usize) {
            return Ok(STG_E_INVALIDPOINTER as u32 as u64);
        }
        *position += available;
        available
    };
    if transferred != 0 {
        memory
            .write_u32(transferred, actual as u32)
            .map_err(fault)?;
    }
    Ok(0)
}

/// Register the hidden vtable methods used only by objects Xenora itself creates.
pub(crate) fn register_object_methods(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let mut names = vec![
        "QueryInterface",
        "AddRef",
        "Release",
        "StreamRead",
        "StreamWrite",
        "StreamSeek",
        "StreamSetSize",
        "StreamCopyTo",
        "StreamCommit",
        "StreamRevert",
        "StreamStat",
        "Unsupported",
        "AgileResolve",
        "RestrictedGetErrorDetails",
        "InspectableGetIids",
        "FactoryRuntimeClassName",
        "FactoryActivateInstance",
        "BufferFactoryCreate",
        "BufferRuntimeClassName",
        "BufferTrustLevel",
        "BufferGetCapacity",
        "BufferGetLength",
        "BufferPutLength",
        "BufferByteAccessBuffer",
    ];
    names.dedup();
    for name in names {
        let state = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| match name {
                "QueryInterface" => query_interface(&state, args, memory),
                "AddRef" => {
                    let mut ext = ext(&state);
                    let object = canonical_object_mut(&mut ext, args.rcx)?;
                    object.references = object
                        .references
                        .checked_add(1)
                        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                    Ok(u64::from(object.references))
                }
                "Release" => release_object(&state, memory, args.rcx).map(u64::from),
                "StreamRead" => stream_args(&state, args, memory, false),
                "StreamWrite" => stream_args(&state, args, memory, true),
                "StreamSeek" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Stream { size, position, .. } = &mut object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let base = match args.r8 as u32 {
                        0 => 0i128,
                        1 => *position as i128,
                        2 => *size as i128,
                        _ => return Ok(E_INVALIDARG as u32 as u64),
                    };
                    let next = base + args.rdx as i64 as i128;
                    if !(0..=i64::MAX as i128).contains(&next) {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    if args.r9 != 0 {
                        memory.write_u64(args.r9, next as u64).map_err(fault)?;
                    }
                    *position = next as u64;
                    Ok(0)
                }
                "StreamSetSize" => {
                    let mut ext = ext(&state);
                    if canonical_address(&ext, args.rcx)
                        .ok()
                        .is_some_and(|p| ext.readonly202.contains(&p))
                    {
                        return Ok(0x80030005);
                    }
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Stream {
                        base,
                        capacity,
                        size,
                        ..
                    } = &mut object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let new_size = args.rdx;
                    if new_size > *capacity as u64 {
                        let Some(grown) = new_size
                            .checked_next_power_of_two()
                            .and_then(|value| usize::try_from(value.max(256)).ok())
                        else {
                            return Ok(E_OUTOFMEMORY as u32 as u64);
                        };
                        match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
                            Ok(new_base) => {
                                *base = new_base;
                                *capacity = grown;
                            }
                            Err(_) => return Ok(E_OUTOFMEMORY as u32 as u64),
                        }
                    }
                    // IStream::SetSize does not change the seek pointer.
                    *size = new_size;
                    Ok(0)
                }
                "StreamCopyTo" => {
                    let written = args.get(4, memory).map_err(fault)?;
                    copy_stream_to(
                        &state, memory, args.rcx, args.rdx, args.r8, args.r9, written,
                    )
                    .map(|hr| hr as u32 as u64)
                }
                "StreamCommit" | "StreamRevert" => Ok(0),
                "StreamStat" => {
                    if args.rdx == 0 {
                        return Ok(STG_E_INVALIDPOINTER as u32 as u64);
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Stream { size, .. } = &object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let mut stat = [0u8; 80];
                    stat[8..12].copy_from_slice(&2u32.to_le_bytes());
                    stat[16..24].copy_from_slice(&size.to_le_bytes());
                    memory.write_bytes(args.rdx, &stat).map_err(fault)?;
                    Ok(0)
                }
                "AgileResolve" => {
                    if args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let iid = read_guid(memory, args.rdx)?;
                    let mut object_ext = ext(&state);
                    let object = object_mut(&mut object_ext, args.rcx)?;
                    let Data::AgileReference {
                        target,
                        iid: captured,
                    } = object.data.clone()
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    if iid != captured {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    }
                    if !object_ext
                        .objects
                        .get(&target)
                        .is_some_and(|target_object| supported(target_object.kind, &iid))
                    {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    }
                    drop(object_ext);
                    let Some(pointer) = interface_pointer(&state, memory, target, &iid)? else {
                        return Ok(E_NOINTERFACE as u32 as u64);
                    };
                    if pointer == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    let mut target_ext = ext(&state);
                    let target_object = canonical_object_mut(&mut target_ext, target)?;
                    target_object.references = target_object
                        .references
                        .checked_add(1)
                        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                    drop(target_ext);
                    memory.write_u64(args.r8, pointer).map_err(fault)?;
                    Ok(0)
                }
                "RestrictedGetErrorDetails" => {
                    let capability_out = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
                    for out in [args.rdx, args.r8, args.r9, capability_out] {
                        if out == 0 {
                            return Ok(E_POINTER as u32 as u64);
                        }
                        memory.write_u64(out, 0).map_err(fault)?;
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::RestrictedError(data) = &object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let description =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.description)?;
                    let restricted =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.description)?;
                    let capability =
                        super::oleauto::alloc_bstr_units(&state, memory, &data.capability_sid)?;
                    memory.write_u64(args.rdx, description).map_err(fault)?;
                    memory
                        .write_u32(args.r8, data.error as u32)
                        .map_err(fault)?;
                    memory.write_u64(args.r9, restricted).map_err(fault)?;
                    memory
                        .write_u64(capability_out, capability)
                        .map_err(fault)?;
                    Ok(0)
                }
                "InspectableGetIids" => {
                    if args.rdx == 0 || args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u32(args.rdx, 0).map_err(fault)?;
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let ext = ext(&state);
                    let canonical = canonical_address(&ext, args.rcx)?;
                    let Some(object) = ext.objects.get(&canonical) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let (iids, count): ([[u8; 16]; 2], usize) = match object.kind {
                        Kind::ActivationFactory => {
                            ([IID_ACTIVATION_FACTORY, IID_BUFFER_FACTORY], 2)
                        }
                        Kind::Buffer => ([IID_BUFFER, [0; 16]], 1),
                        _ => return Ok(E_INVALIDARG as u32 as u64),
                    };
                    drop(ext);
                    let Some(heap) = super::com::task_heap(&state, memory) else {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    };
                    let allocation = memory.map_heap_allocation(heap, 16 * count).unwrap_or(0);
                    if allocation == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    for (index, iid) in iids[..count].iter().enumerate() {
                        memory
                            .write_bytes(allocation + (16 * index) as u64, iid)
                            .map_err(fault)?;
                    }
                    memory.write_u32(args.rdx, count as u32).map_err(fault)?;
                    memory.write_u64(args.r8, allocation).map_err(fault)?;
                    Ok(0)
                }
                "FactoryRuntimeClassName" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let (units, len) = buffer_class_name_units();
                    let string = super::winrt::create_owned_hstring(&state, memory, &units[..len])
                        .unwrap_or(0);
                    if string == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.rdx, string).map_err(fault)?;
                    Ok(0)
                }
                "FactoryActivateInstance" => {
                    if args.rdx == 0 {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    // Windows.Storage.Streams.Buffer is activatable only through
                    // IBufferFactory::Create(capacity); it has no zero-argument
                    // default constructor, so this is the documented factory result.
                    Ok(0x8000_4001u32 as u64) // E_NOTIMPL
                }
                "BufferFactoryCreate" => {
                    if args.r8 == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.r8, 0).map_err(fault)?;
                    let capacity = args.rdx as u32;
                    if capacity > 0x7fff_ffff {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    let bytes = capacity.max(1) as usize;
                    let Ok(base) = memory.map_heap_allocation(PROCESS_HEAP, bytes) else {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    };
                    let object = allocate_object(
                        &state,
                        memory,
                        Kind::Buffer,
                        Data::Buffer {
                            base,
                            length: 0,
                            capacity,
                        },
                    )?;
                    if object == 0 {
                        memory.release_heap_allocation(PROCESS_HEAP, base);
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.r8, object).map_err(fault)?;
                    Ok(0)
                }
                "BufferByteAccessBuffer" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let ext = ext(&state);
                    let canonical = canonical_address(&ext, args.rcx)?;
                    let Some(object) = ext.objects.get(&canonical) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Buffer { base, .. } = object.data else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    memory.write_u64(args.rdx, base).map_err(fault)?;
                    Ok(0)
                }
                "BufferRuntimeClassName" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u64(args.rdx, 0).map_err(fault)?;
                    let (units, len) = buffer_class_name_units();
                    let string = super::winrt::create_owned_hstring(&state, memory, &units[..len])
                        .unwrap_or(0);
                    if string == 0 {
                        return Ok(E_OUTOFMEMORY as u32 as u64);
                    }
                    memory.write_u64(args.rdx, string).map_err(fault)?;
                    Ok(0)
                }
                "BufferTrustLevel" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    memory.write_u32(args.rdx, 0).map_err(fault)?;
                    Ok(0)
                }
                "BufferGetCapacity" | "BufferGetLength" => {
                    if args.rdx == 0 {
                        return Ok(E_POINTER as u32 as u64);
                    }
                    let ext = ext(&state);
                    let Some(object) = ext.objects.get(&args.rcx) else {
                        return Err(ExitReason::IllegalInstruction(0xfe));
                    };
                    let Data::Buffer {
                        length, capacity, ..
                    } = object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    memory
                        .write_u32(
                            args.rdx,
                            if name == "BufferGetCapacity" {
                                capacity
                            } else {
                                length
                            },
                        )
                        .map_err(fault)?;
                    Ok(0)
                }
                "BufferPutLength" => {
                    let mut ext = ext(&state);
                    let object = object_mut(&mut ext, args.rcx)?;
                    let Data::Buffer {
                        length, capacity, ..
                    } = &mut object.data
                    else {
                        return Ok(E_INVALIDARG as u32 as u64);
                    };
                    let requested = args.rdx as u32;
                    if requested > *capacity {
                        return Ok(E_INVALIDARG as u32 as u64);
                    }
                    *length = requested;
                    Ok(0)
                }
                _ => Ok(STG_E_INVALIDFUNCTION as u32 as u64),
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let mut methods = BTreeMap::new();
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "StreamRead",
        "StreamWrite",
        "StreamSeek",
        "StreamSetSize",
        "StreamCopyTo",
        "StreamCommit",
        "StreamRevert",
        "StreamStat",
        "Unsupported",
        "AgileResolve",
        "RestrictedGetErrorDetails",
        "InspectableGetIids",
        "FactoryRuntimeClassName",
        "FactoryActivateInstance",
        "BufferFactoryCreate",
        "BufferRuntimeClassName",
        "BufferTrustLevel",
        "BufferGetCapacity",
        "BufferGetLength",
        "BufferPutLength",
        "BufferByteAccessBuffer",
    ] {
        if let Some(index) = registry.service_index(MODULE, name) {
            methods.insert(name, trampolines.expose(index));
        }
    }
    ext(state).methods = Some(methods);
}

// PHOENIX 202: read-only snapshot of a guest-provisioned file. Never opens a host path.
pub(super) fn register_file_stream202(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = s.clone();
    let module = "api-ms-win-shcore-stream-l1-1-0.dll";
    if r.binding(module, "SHCreateStreamOnFileW").is_some() {
        return;
    }
    r.register_with_status(
        module,
        "SHCreateStreamOnFileW",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.r8 == 0 || a.rcx == 0 {
                return Ok(0x80070057);
            }
            m.check_write(a.r8, 8).map_err(fault)?;
            m.write_u64(a.r8, 0).map_err(fault)?;
            // Read-only, deny-none or deny-write sharing; no create, truncate or host I/O.
            if !matches!(a.rdx as u32, 0x20 | 0x40) {
                return Ok(0x80030001);
            }
            let mut units = Vec::new();
            let mut ended = false;
            for i in 0..32768u64 {
                let Some(p) = a.rcx.checked_add(2 * i) else {
                    return Ok(0x80070057);
                };
                let v = m.read_u16(p).map_err(fault)?;
                if v == 0 {
                    ended = true;
                    break;
                }
                units.push(v);
            }
            if !ended {
                return Ok(0x80070057);
            }
            let Ok(path) = String::from_utf16(&units) else {
                return Ok(0x80070057);
            };
            let Some(data) = st.file_contents(&path) else {
                return Ok(0x80070002);
            };
            if data.len() > 16 * 1024 * 1024 {
                return Ok(0x8007000e);
            }
            let cap = data.len().max(1);
            let Ok(base) = m.map_heap_allocation(PROCESS_HEAP, cap) else {
                return Ok(0x8007000e);
            };
            if let Err(e) = m.write_bytes(base, &data) {
                m.release_heap_allocation(PROCESS_HEAP, base);
                return Err(fault(e));
            }
            let obj = match allocate_object(
                &st,
                m,
                Kind::Stream,
                Data::Stream {
                    base,
                    capacity: cap,
                    size: data.len() as u64,
                    position: 0,
                    release_memory: true,
                },
            ) {
                Ok(v) if v != 0 => v,
                Ok(_) => {
                    m.release_heap_allocation(PROCESS_HEAP, base);
                    return Ok(0x8007000e);
                }
                Err(e) => {
                    m.release_heap_allocation(PROCESS_HEAP, base);
                    return Err(e);
                }
            };
            ext(&st).readonly202.insert(obj);
            m.write_u64(a.r8, obj).map_err(fault)?;
            Ok(0)
        },
    );
}
