fn stream_write_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    bytes: &[u8],
) -> i32 {
    let mut ext = ext(state);
    if canonical_address(&ext, stream)
        .ok()
        .is_some_and(|p| ext.readonly202.contains(&p))
    {
        return 0x80030005u32 as i32;
    }
    let Some(object) = ext.objects.get_mut(&stream) else {
        return E_INVALIDARG;
    };
    if object.kind != Kind::Stream {
        return E_INVALIDARG;
    }
    let Data::Stream {
        base,
        capacity,
        size,
        position,
        ..
    } = &mut object.data
    else {
        return E_INVALIDARG;
    };
    let end = match position.checked_add(bytes.len() as u64) {
        Some(end) => end,
        None => return E_INVALIDARG,
    };
    if end > *capacity as u64 {
        let Some(grown) = end
            .checked_next_power_of_two()
            .and_then(|value| usize::try_from(value.max(256)).ok())
        else {
            return E_OUTOFMEMORY;
        };
        match memory.resize_heap_allocation(PROCESS_HEAP, *base, grown, false) {
            Ok(new_base) => {
                *base = new_base;
                *capacity = grown;
            }
            Err(_) => return E_OUTOFMEMORY,
        }
    }
    if memory.write_bytes(*base + *position, bytes).is_err() {
        return STG_E_INVALIDPOINTER;
    }
    *position = end;
    *size = (*size).max(end);
    0
}

/// Consume the remaining bytes of a registered process-local IStream.
/// No guest callbacks, host I/O, ownership transfer or unbounded allocation.
#[cfg(feature = "native-xsd")]
pub(crate) fn read_xml_stream_lix(
    state: &ServicesState,
    memory: &GuestMemory,
    address: u64,
) -> Result<Vec<u8>, u64> {
    const LIMIT: u64 = 2 * 1024 * 1024;
    let mut table = ext(state);
    let canonical = canonical_address(&table, address).map_err(|_| 0x80004002u64)?;
    let object = table.objects.get_mut(&canonical).ok_or(0x80004002u64)?;
    if object.kind != Kind::Stream {
        return Err(0x80004002);
    }
    let Data::Stream {
        base,
        capacity,
        size,
        position,
        ..
    } = &mut object.data
    else {
        return Err(0x80004002);
    };
    if *size > *capacity as u64 {
        return Err(0x8003001e);
    }
    let remaining = size.saturating_sub(*position);
    if remaining > LIMIT {
        return Err(0x8007000e);
    }
    if remaining == 0 {
        return Ok(Vec::new());
    }
    let start = base.checked_add(*position).ok_or(0x8003001eu64)?;
    let mut data = vec![0u8; remaining as usize];
    memory
        .read_bytes(start, &mut data)
        .map_err(|_| 0x8003001eu64)?;
    *position = *size;
    Ok(data)
}

fn stream_read_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    offset: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let ext = ext(state);
    let object = ext.objects.get(&stream)?;
    let Data::Stream { base, size, .. } = &object.data else {
        return None;
    };
    if offset.checked_add(len as u64)? > *size {
        return None;
    }
    let mut bytes = vec![0; len];
    memory.read_bytes(base + offset, &mut bytes).ok()?;
    Some(bytes)
}

/// Read exactly `out.len()` stream bytes into caller storage.
fn stream_read_into(
    state: &ServicesState,
    memory: &GuestMemory,
    stream: u64,
    offset: u64,
    out: &mut [u8],
) -> bool {
    let ext = ext(state);
    let Some(object) = ext.objects.get(&stream) else {
        return false;
    };
    let Data::Stream { base, size, .. } = &object.data else {
        return false;
    };
    if offset
        .checked_add(out.len() as u64)
        .is_none_or(|end| end > *size)
    {
        return false;
    }
    memory.read_bytes(base + offset, out).is_ok()
}

/// Move `len` bytes between two guest regions through at most one heap
/// allocation: small transfers use a stack buffer.
fn transfer_bytes(memory: &mut GuestMemory, from: u64, to: u64, len: usize) -> bool {
    const STACK_TRANSFER: usize = 256;
    if len <= STACK_TRANSFER {
        let mut buffer = [0u8; STACK_TRANSFER];
        let buffer = &mut buffer[..len];
        memory.read_bytes(from, buffer).is_ok() && memory.write_bytes(to, buffer).is_ok()
    } else {
        let mut buffer = vec![0; len];
        memory.read_bytes(from, &mut buffer).is_ok() && memory.write_bytes(to, &buffer).is_ok()
    }
}

/// CopyTo for distinct process-local streams. No foreign COM invocation or
/// shared-backing/self-copy semantics are implied by this bounded subset.
#[allow(clippy::too_many_arguments)]
fn copy_stream_to(
    state: &ServicesState,
    memory: &mut GuestMemory,
    source: u64,
    destination: u64,
    requested: u64,
    read_out: u64,
    written_out: u64,
) -> Outcome<i32> {
    for output in [read_out, written_out] {
        if output != 0 {
            memory.check_write(output, 8).map_err(fault)?;
        }
    }
    if source == 0 || destination == 0 {
        return Ok(STG_E_INVALIDPOINTER);
    }
    let (
        Some((
            Kind::Stream,
            Data::Stream {
                base: source_base,
                size,
                position,
                ..
            },
        )),
        Some((
            Kind::Stream,
            Data::Stream {
                base: destination_base,
                ..
            },
        )),
    ) = (object_data(state, source), object_data(state, destination))
    else {
        return Ok(STG_E_INVALIDFUNCTION);
    };
    if source == destination || source_base == destination_base {
        return Ok(STG_E_INVALIDFUNCTION);
    }
    let count = size.saturating_sub(position).min(requested);
    if count > 16 * 1024 * 1024 {
        return Ok(STG_E_INVALIDFUNCTION);
    }
    if count != 0 {
        let Some(bytes) = stream_read_bytes(state, memory, source, position, count as usize) else {
            return Ok(STG_E_INVALIDPOINTER);
        };
        let hr = stream_write_bytes(state, memory, destination, &bytes);
        if hr != S_OK {
            return Ok(hr);
        }
        stream_set_position(state, source, position + count);
    }
    for output in [read_out, written_out] {
        if output != 0 {
            memory.write_u64(output, count).map_err(fault)?;
        }
    }
    Ok(S_OK)
}

fn stream_position(state: &ServicesState, stream: u64) -> Option<u64> {
    let ext = ext(state);
    let Data::Stream { position, .. } = &ext.objects.get(&stream)?.data else {
        return None;
    };
    Some(*position)
}

fn stream_set_position(state: &ServicesState, stream: u64, next: u64) {
    let mut ext = ext(state);
    if let Some(object) = ext.objects.get_mut(&stream)
        && let Data::Stream { position, .. } = &mut object.data
    {
        *position = next;
    }
}

fn stream_zero_bytes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    stream: u64,
    offset: u64,
    len: usize,
) -> bool {
    let ext = ext(state);
    let Some(object) = ext.objects.get(&stream) else {
        return false;
    };
    let Data::Stream { base, size, .. } = &object.data else {
        return false;
    };
    if offset.checked_add(len as u64).is_none_or(|end| end > *size) {
        return false;
    }
    let zeros = [0u8; 32];
    let mut written = 0;
    while written < len {
        let chunk = (len - written).min(zeros.len());
        if memory
            .write_bytes(base + offset + written as u64, &zeros[..chunk])
            .is_err()
        {
            return false;
        }
        written += chunk;
    }
    true
}

fn stream_rewind(state: &ServicesState, stream: u64) -> bool {
    let mut ext = ext(state);
    let Some(object) = ext.objects.get_mut(&stream) else {
        return false;
    };
    let Data::Stream { position, .. } = &mut object.data else {
        return false;
    };
    *position = 0;
    true
}

pub(super) fn addref_object(state: &ServicesState, address: u64) -> Outcome<bool> {
    let mut ext = ext(state);
    if !ext.objects.contains_key(&address) {
        return Ok(false);
    }
    let object = canonical_object_mut(&mut ext, address)?;
    object.references = object
        .references
        .checked_add(1)
        .ok_or(ExitReason::IllegalInstruction(0xfe))?;
    Ok(true)
}

pub(super) fn release_known_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    address: u64,
) -> Outcome<Option<u32>> {
    if !ext(state).objects.contains_key(&address) {
        return Ok(None);
    }
    release_object(state, memory, address).map(Some)
}

pub(super) fn object_data(state: &ServicesState, address: u64) -> Option<(Kind, Data)> {
    let ext = ext(state);
    let canonical = ext
        .objects
        .get(&address)
        .map(|object| object.owner.unwrap_or(address))?;
    ext.objects
        .get(&canonical)
        .map(|object| (object.kind, object.data.clone()))
}

pub(super) fn create_object(
    state: &ServicesState,
    memory: &mut GuestMemory,
    kind: Kind,
    data: Data,
) -> Outcome<u64> {
    allocate_object(state, memory, kind, data)
}

fn marshal_record(object: u64, iid: &[u8; 16]) -> [u8; MARSHAL_LEN] {
    let mut record = [0u8; MARSHAL_LEN];
    record[..8].copy_from_slice(MARSHAL_MAGIC);
    record[8..16].copy_from_slice(&object.to_le_bytes());
    record[16..].copy_from_slice(iid);
    record
}

fn unmarshal_record(bytes: &[u8]) -> Option<(u64, [u8; 16])> {
    if bytes.len() != MARSHAL_LEN || bytes[..8] != MARSHAL_MAGIC[..] {
        return None;
    }
    let object = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let iid: [u8; 16] = bytes[16..32].try_into().ok()?;
    Some((object, iid))
}
