pub(super) fn allocate_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    kind: Kind,
    data: Data,
) -> Outcome<u64> {
    let mut ext = ext(state);
    let Some(methods) = ext.methods.clone() else {
        return Ok(0);
    };
    let heap = match ext.heap.filter(|heap| memory.has_heap(*heap)) {
        Some(heap) => heap,
        None => {
            let Some(heap) = memory.create_private_heap(0) else {
                return Ok(0);
            };
            ext.heap = Some(heap);
            heap
        }
    };
    let slots = match kind {
        Kind::Stream => 14,
        Kind::AgileReference | Kind::RestrictedError => 4,
        Kind::ActivationFactory | Kind::BufferFactory => 7,
        Kind::BufferByteAccess => 4,
        Kind::Buffer | Kind::BufferMarshaler => 9,
        Kind::FreeThreadedMarshaler => 3,
    };
    let bytes = 8 + slots * 8;
    let Ok(address) = memory.map_heap_allocation(heap, bytes) else {
        return Ok(0);
    };
    let mut image = vec![0u8; bytes];
    image[..8].copy_from_slice(&(address + 8).to_le_bytes());
    let method = |name: &str| *methods.get(name).unwrap_or(&0);
    let entries: Vec<u64> = match kind {
        Kind::Stream => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("StreamRead"),
            method("StreamWrite"),
            method("StreamSeek"),
            method("StreamSetSize"),
            method("StreamCopyTo"),
            method("StreamCommit"),
            method("StreamRevert"),
            method("Unsupported"),
            method("Unsupported"),
            method("StreamStat"),
            method("Unsupported"),
        ],
        Kind::AgileReference => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("AgileResolve"),
        ],
        Kind::RestrictedError => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("RestrictedGetErrorDetails"),
        ],
        Kind::ActivationFactory => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("FactoryRuntimeClassName"),
            method("BufferTrustLevel"),
            method("FactoryActivateInstance"),
        ],
        Kind::BufferFactory => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("FactoryRuntimeClassName"),
            method("BufferTrustLevel"),
            method("BufferFactoryCreate"),
        ],
        Kind::Buffer => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("InspectableGetIids"),
            method("BufferRuntimeClassName"),
            method("BufferTrustLevel"),
            method("BufferGetCapacity"),
            method("BufferGetLength"),
            method("BufferPutLength"),
        ],
        Kind::BufferByteAccess => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("BufferByteAccessBuffer"),
        ],
        Kind::BufferMarshaler => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
            method("Unsupported"),
        ],
        Kind::FreeThreadedMarshaler => vec![
            method("QueryInterface"),
            method("AddRef"),
            method("Release"),
        ],
    };
    for (index, entry) in entries.iter().enumerate() {
        image[8 + index * 8..16 + index * 8].copy_from_slice(&entry.to_le_bytes());
    }
    if let Err(error) = memory.write_bytes(address, &image) {
        memory.release_heap_allocation(heap, address);
        return Err(fault(error));
    }
    ext.objects.insert(
        address,
        Object {
            kind,
            references: 1,
            data,
            owner: None,
        },
    );
    Ok(address)
}

fn object_mut(ext: &mut ComExt, address: u64) -> Result<&mut Object, ExitReason> {
    ext.objects
        .get_mut(&address)
        .ok_or(ExitReason::IllegalInstruction(0xfe))
}

fn canonical_address(ext: &ComExt, address: u64) -> Result<u64, ExitReason> {
    let object = ext
        .objects
        .get(&address)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    Ok(object.owner.unwrap_or(address))
}

fn canonical_object_mut(ext: &mut ComExt, address: u64) -> Result<&mut Object, ExitReason> {
    let canonical = canonical_address(ext, address)?;
    ext.objects
        .get_mut(&canonical)
        .ok_or(ExitReason::IllegalInstruction(0xfe))
}

/// Returns or allocates the guest-visible view for one interface of a canonical object.
///
/// All views share the canonical object's reference count. The view allocation itself does
/// not own a reference; callers add the reference when returning the view through QI-like logic.
fn interface_view(
    state: &ServicesState,
    memory: &mut GuestMemory,
    canonical: u64,
    kind: Kind,
) -> Outcome<u64> {
    {
        let ext = ext(state);
        if !ext.objects.contains_key(&canonical) {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        if let Some(existing) = ext.aliases.get(&canonical).and_then(|aliases| {
            aliases.iter().copied().find(|address| {
                ext.objects
                    .get(address)
                    .is_some_and(|object| object.kind == kind)
            })
        }) {
            return Ok(existing);
        }
    }
    let view = allocate_object(state, memory, kind, Data::InterfaceView)?;
    if view == 0 {
        return Ok(0);
    }
    let mut ext = ext(state);
    if !ext.objects.contains_key(&canonical) {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    let object = object_mut(&mut ext, view)?;
    object.owner = Some(canonical);
    object.references = 0;
    ext.aliases.entry(canonical).or_default().insert(view);
    Ok(view)
}

/// Maps an IID implemented by a canonical object to either the canonical pointer (`None`)
/// or an interface-specific view kind (`Some(kind)`). The outer `None` means unsupported.
fn requested_interface(kind: Kind, iid: &[u8; 16]) -> Option<Option<Kind>> {
    if *iid == IID_UNKNOWN {
        return Some(None);
    }
    match kind {
        Kind::Stream => (*iid == IID_STREAM || *iid == IID_SEQUENTIAL_STREAM).then_some(Some(Kind::Stream)),
        Kind::FreeThreadedMarshaler => {
            (*iid == IID_MARSHAL).then_some(Some(Kind::FreeThreadedMarshaler))
        }
        Kind::AgileReference => {
            if *iid == IID_AGILE_OBJECT {
                Some(None)
            } else {
                (*iid == IID_AGILE_REFERENCE).then_some(Some(Kind::AgileReference))
            }
        }
        Kind::RestrictedError => {
            (*iid == IID_RESTRICTED_ERROR_INFO).then_some(Some(Kind::RestrictedError))
        }
        Kind::ActivationFactory => {
            if *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT {
                Some(None)
            } else if *iid == IID_ACTIVATION_FACTORY {
                Some(Some(Kind::ActivationFactory))
            } else {
                (*iid == IID_BUFFER_FACTORY).then_some(Some(Kind::BufferFactory))
            }
        }
        Kind::Buffer => {
            if *iid == IID_INSPECTABLE || *iid == IID_AGILE_OBJECT {
                Some(None)
            } else if *iid == IID_BUFFER {
                Some(Some(Kind::Buffer))
            } else {
                (*iid == IID_BUFFER_BYTE_ACCESS).then_some(Some(Kind::BufferByteAccess))
            }
        }
        Kind::BufferMarshaler => (*iid == IID_MARSHAL).then_some(Some(Kind::BufferMarshaler)),
        // These kinds are views, never canonical logical objects.
        Kind::BufferFactory | Kind::BufferByteAccess => None,
    }
}

/// Resolves the correct guest interface pointer without changing the shared reference count.
/// `Some(0)` denotes allocation failure; `None` means the interface is unsupported.
pub(super) fn interface_pointer(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
    iid: &[u8; 16],
) -> Outcome<Option<u64>> {
    let (canonical, current_kind, canonical_kind, request) = {
        let ext = ext(state);
        let object = ext
            .objects
            .get(&address)
            .ok_or(ExitReason::IllegalInstruction(0xfe))?;
        let canonical = object.owner.unwrap_or(address);
        let canonical_kind = ext
            .objects
            .get(&canonical)
            .ok_or(ExitReason::IllegalInstruction(0xfe))?
            .kind;
        let Some(request) = requested_interface(canonical_kind, iid) else {
            return Ok(None);
        };
        (canonical, object.kind, canonical_kind, request)
    };
    let Some(target) = request else {
        return Ok(Some(canonical));
    };
    if target == current_kind {
        return Ok(Some(address));
    }
    if target == canonical_kind {
        return Ok(Some(canonical));
    }
    interface_view(state, memory, canonical, target).map(Some)
}

pub(super) fn release_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Outcome<u32> {
    let mut ext = ext(state);
    let canonical = canonical_address(&ext, address)?;
    let object = ext
        .objects
        .get_mut(&canonical)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    object.references = object.references.saturating_sub(1);
    let remaining = object.references;
    if remaining == 0 {
        let object = ext
            .objects
            .remove(&canonical)
            .expect("object still present");
        let mut views = ext
            .aliases
            .remove(&canonical)
            .unwrap_or_default()
            .into_iter()
            .collect::<Vec<_>>();
        views.sort_unstable();
        for view in &views {
            ext.objects.remove(view);
        }
        let agile_target = match &object.data {
            Data::AgileReference { target, .. } => Some(*target),
            _ => None,
        };
        if let Data::Stream {
            base,
            release_memory: true,
            ..
        } = &object.data
        {
            memory.release_heap_allocation(PROCESS_HEAP, *base);
        }
        if let Data::Buffer { base, .. } = object.data
            && base != 0
        {
            memory.release_heap_allocation(PROCESS_HEAP, base);
        }
        ext.readonly202.remove(&canonical);
        let heap = ext.heap.ok_or(ExitReason::IllegalInstruction(0xfe))?;
        for allocation in views.iter().chain([canonical].iter()) {
            if !memory.release_heap_allocation(heap, *allocation) {
                return Err(fault(MemoryError::UnmappedAddress(*allocation)));
            }
        }
        drop(ext);
        if let Some(target) = agile_target {
            let _ = release_object(state, memory, target)?;
        }
    }
    Ok(remaining)
}

