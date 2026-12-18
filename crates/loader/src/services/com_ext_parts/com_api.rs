/// Report explicit apartments and an implicit MTA while a process MTA exists.
pub(crate) fn co_get_apartment_type(
    context: &mut ServiceContext<'_>,
    apt_type: u64,
    qualifier: u64,
) -> Outcome<i32> {
    if apt_type == 0 || qualifier == 0 {
        return Ok(E_INVALIDARG);
    }
    let (apartment, qualifier_value) = {
        let com = context.state.com();
        let Some(apartment) = com.apartment_type(context.teb) else {
            return Ok(CO_E_NOTINITIALIZED);
        };
        (apartment, u32::from(com.membership(context.teb).is_none()))
    };
    context.memory.check_write(apt_type, 4).map_err(fault)?;
    context.memory.check_write(qualifier, 4).map_err(fault)?;
    context
        .memory
        .write_u32(apt_type, apartment as u32)
        .map_err(fault)?;
    context
        .memory
        .write_u32(qualifier, qualifier_value)
        .map_err(fault)?;
    Ok(S_OK)
}

/// CoIncrementMTAUsage keeps Xenora's process-local MTA representation alive.
pub(crate) fn co_increment_mta_usage(
    context: &mut ServiceContext<'_>,
    cookie_out: u64,
) -> Outcome<i32> {
    if cookie_out == 0 {
        return Ok(E_POINTER);
    }
    context
        .state
        .com()
        .increment_mta216(context.memory, cookie_out)
}

/// CoDecrementMTAUsage consumes exactly one live cookie.
pub(crate) fn co_decrement_mta_usage(
    context: &mut ServiceContext<'_>,
    cookie: u64,
) -> Outcome<i32> {
    let removed = context.state.com().decrement_mta216(cookie);
    if !removed {
        return Ok(E_INVALIDARG);
    }
    super::com_fixture::retire_inactive(context.state, context.memory)?;
    super::com_provider::retire_inactive(context.state, context.memory)?;
    Ok(S_OK)
}

/// CoWaitForMultipleHandles maps the documented COM wait onto kernel waitables.
pub(crate) fn co_wait_for_multiple_handles(
    context: &mut ServiceContext<'_>,
    flags: u32,
    timeout: u32,
    count: u32,
    handles: u64,
    index_out: u64,
) -> Outcome<i32> {
    if index_out == 0 || handles == 0 || flags & !1 != 0 {
        return Ok(E_INVALIDARG);
    }
    if count == 0 {
        return Ok(RPC_E_NO_SYNC);
    }
    // Validate the output before consuming a waitable.
    context.memory.check_write(index_out, 4).map_err(fault)?;
    let all = u32::from(flags & 1 != 0);
    let result = super::events::wait_for_multiple(
        context.state,
        context.memory,
        context.teb,
        count,
        handles,
        all,
        timeout,
        0,
        false,
    )?;
    if result == WAIT_FAILED {
        return Ok(E_INVALIDARG);
    }
    if result == WAIT_TIMEOUT {
        return Ok(RPC_S_CALLPENDING);
    }
    context.memory.write_u32(index_out, result).map_err(fault)?;
    Ok(S_OK)
}

/// CreateStreamOnHGlobal creates a guest-visible IStream over fixed process-heap memory.
pub(crate) fn create_stream_on_hglobal(
    context: &mut ServiceContext<'_>,
    global: u64,
    delete_on_release: bool,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let (base, capacity, release_memory) = if global == 0 {
        let Ok(base) = context.memory.map_heap_allocation(PROCESS_HEAP, 1) else {
            return Ok(E_OUTOFMEMORY);
        };
        (base, 1, true)
    } else {
        let Some(size) = context.memory.heap_allocation_size(PROCESS_HEAP, global) else {
            return Ok(E_INVALIDARG);
        };
        (global, size.max(1), delete_on_release)
    };
    let allocation = allocate_object(
        context.state,
        context.memory,
        Kind::Stream,
        Data::Stream {
            base,
            capacity,
            // A caller-supplied HGLOBAL initially contains capacity bytes;
            // a newly allocated empty stream starts with zero logical bytes.
            size: if global == 0 { 0 } else { capacity as u64 },
            position: 0,
            release_memory,
        },
    );
    let object = match allocation {
        Ok(object) if object != 0 => object,
        outcome => {
            // Caller-supplied storage remains caller-owned on failure.
            if global == 0 {
                context.memory.release_heap_allocation(PROCESS_HEAP, base);
            }
            return outcome.map(|_| E_OUTOFMEMORY);
        }
    };
    context.memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

/// CoCreateFreeThreadedMarshaler returns a real host object for in-proc use.
pub(crate) fn co_create_free_threaded_marshaler(
    context: &mut ServiceContext<'_>,
    outer: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let object = allocate_object(
        context.state,
        context.memory,
        Kind::FreeThreadedMarshaler,
        Data::FreeThreadedMarshaler { _outer: outer },
    )?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    context.memory.write_u64(output, object).map_err(fault)?;
    Ok(S_OK)
}

/// CoGetMarshalSizeMax reports the exact size of Xenora's in-process marshal record.
pub(crate) fn co_get_marshal_size_max(
    context: &mut ServiceContext<'_>,
    size: u64,
    iid_address: u64,
    object: u64,
    destination: u32,
    reserved: u64,
    flags: u32,
) -> Outcome<i32> {
    if size == 0 || object == 0 {
        return Ok(E_POINTER);
    }
    if iid_address == 0 || reserved != 0 {
        return Ok(E_INVALIDARG);
    }
    if context.state.com().apartment_type(context.teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if destination != MSHCTX_INPROC || flags != MSHLFLAGS_NORMAL {
        return Ok(CO_E_NOT_SUPPORTED);
    }
    let iid = read_guid(context.memory, iid_address)?;
    let ext = ext(context.state);
    let Some(entry) = ext.objects.get(&object) else {
        return Ok(E_INVALIDARG);
    };
    let canonical = entry.owner.unwrap_or(object);
    let Some(target) = ext.objects.get(&canonical) else {
        return Ok(E_INVALIDARG);
    };
    if !supported(target.kind, &iid) {
        return Ok(E_NOINTERFACE);
    }
    drop(ext);
    context
        .memory
        .write_u32(size, MARSHAL_LEN as u32)
        .map_err(fault)?;
    Ok(S_OK)
}

/// CoMarshalInterface serializes a bounded in-proc object reference into a host stream.
pub(crate) fn co_marshal_interface(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    object: u64,
    destination: u32,
    reserved: u64,
    flags: u32,
) -> Outcome<i32> {
    if stream == 0 || iid_address == 0 || object == 0 || reserved != 0 {
        return Ok(E_INVALIDARG);
    }
    if context.state.com().apartment_type(context.teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if destination != MSHCTX_INPROC || flags != MSHLFLAGS_NORMAL {
        return Ok(CO_E_NOT_SUPPORTED);
    }
    let iid = read_guid(context.memory, iid_address)?;
    let canonical = {
        let mut ext = ext(context.state);
        let Some(entry) = ext.objects.get(&object) else {
            return Ok(E_INVALIDARG);
        };
        let canonical = entry.owner.unwrap_or(object);
        let Some(target) = ext.objects.get_mut(&canonical) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
        canonical
    };
    let record = marshal_record(canonical, &iid);
    let result = stream_write_bytes(context.state, context.memory, stream, &record);
    if result != 0 {
        let _ = release_object(context.state, context.memory, canonical);
    }
    Ok(result)
}

/// CoMarshalInterThreadInterfaceInStream creates a stream, writes one normal
/// in-process marshal record and rewinds it for the receiving thread.
pub(crate) fn co_marshal_inter_thread_interface_in_stream(
    context: &mut ServiceContext<'_>,
    iid_address: u64,
    object: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let created = create_stream_on_hglobal(context, 0, true, output)?;
    if created != S_OK {
        return Ok(created);
    }
    let stream = context.memory.read_u64(output).map_err(fault)?;
    let result = co_marshal_interface(
        context,
        stream,
        iid_address,
        object,
        MSHCTX_INPROC,
        0,
        MSHLFLAGS_NORMAL,
    );
    let result = match result {
        Ok(hr) => hr,
        Err(error) => {
            let _ = release_object(context.state, context.memory, stream);
            context.memory.write_u64(output, 0).map_err(fault)?;
            return Err(error);
        }
    };
    if result != S_OK || !stream_rewind(context.state, stream) {
        let _ = release_object(context.state, context.memory, stream);
        context.memory.write_u64(output, 0).map_err(fault)?;
        return Ok(if result == S_OK { E_INVALIDARG } else { result });
    }
    Ok(S_OK)
}

/// CoUnmarshalInterface consumes one normal in-proc marshal reference without
/// releasing the stream object itself.
pub(crate) fn co_unmarshal_interface(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    output: u64,
) -> Outcome<i32> {
    if stream == 0 || iid_address == 0 || output == 0 {
        return Ok(E_INVALIDARG);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    let Some(position) = stream_position(context.state, stream) else {
        return Ok(E_INVALIDARG);
    };
    let mut bytes = [0u8; MARSHAL_LEN];
    if !stream_read_into(context.state, context.memory, stream, position, &mut bytes) {
        return Ok(E_INVALIDARG);
    }
    stream_set_position(context.state, stream, position + MARSHAL_LEN as u64);
    let Some((object, marshaled_iid)) = unmarshal_record(&bytes) else {
        return Ok(E_INVALIDARG);
    };
    let requested = read_guid(context.memory, iid_address)?;
    // IID_NULL requests the interface carried by the marshal record.
    if requested != [0; 16] && requested != marshaled_iid {
        return Ok(E_INVALIDARG);
    }
    let requested = marshaled_iid;
    let exists = {
        let ext = ext(context.state);
        ext.objects
            .get(&object)
            .is_some_and(|target| supported(target.kind, &requested))
    };
    if !exists {
        return Ok(E_INVALIDARG);
    }
    match interface_pointer(context.state, context.memory, object, &requested)? {
        Some(0) => Ok(E_OUTOFMEMORY),
        Some(pointer) => {
            context.memory.write_u64(output, pointer).map_err(fault)?;
            // MSHLFLAGS_NORMAL marshal data is one-shot: a successful
            // unmarshal consumes the implicit CoReleaseMarshalData operation.
            // Xenora transfers that same reference to the output and then
            // invalidates the process-local record so rewinding the stream
            // cannot manufacture additional references.
            let _ = stream_zero_bytes(context.state, context.memory, stream, position, MARSHAL_LEN);
            Ok(S_OK)
        }
        None => Ok(E_NOINTERFACE),
    }
}

/// CoGetInterfaceAndReleaseStream unmarshals an in-proc reference and always releases the stream.
pub(crate) fn co_get_interface_and_release_stream(
    context: &mut ServiceContext<'_>,
    stream: u64,
    iid_address: u64,
    output: u64,
) -> Outcome<i32> {
    let result = co_unmarshal_interface(context, stream, iid_address, output);
    if stream != 0 {
        let _ = release_object(context.state, context.memory, stream);
    }
    result
}

/// CoReleaseMarshalData releases the reference owned by one in-proc marshal record.
pub(crate) fn co_release_marshal_data(
    context: &mut ServiceContext<'_>,
    stream: u64,
) -> Outcome<i32> {
    let Some(position) = stream_position(context.state, stream) else {
        return Ok(E_INVALIDARG);
    };
    let mut bytes = [0u8; MARSHAL_LEN];
    if !stream_read_into(context.state, context.memory, stream, position, &mut bytes) {
        return Ok(E_INVALIDARG);
    }
    stream_set_position(context.state, stream, position + MARSHAL_LEN as u64);
    let Some((object, _)) = unmarshal_record(&bytes) else {
        return Ok(E_INVALIDARG);
    };
    let _ = release_object(context.state, context.memory, object)?;
    // Releasing normal marshal data consumes its serialized reference. Prevent
    // a rewound stream from manufacturing another unowned interface reference.
    let _ = stream_zero_bytes(context.state, context.memory, stream, position, MARSHAL_LEN);
    Ok(S_OK)
}

/// CoDisconnectObject has no remote-process connections to remove in Xenora's
/// current process-local COM implementation. Success is therefore limited to
/// objects this implementation owns and can identify. Foreign/provider objects
/// are rejected because their private IPC state cannot be inspected truthfully.
pub(crate) fn co_disconnect_object(
    context: &mut ServiceContext<'_>,
    object: u64,
    reserved: u32,
) -> Outcome<i32> {
    if object == 0 || reserved != 0 {
        return Ok(E_INVALIDARG);
    }
    if context.state.com().apartment_type(context.teb).is_none() {
        return Ok(CO_E_NOTINITIALIZED);
    }
    if !ext(context.state).objects.contains_key(&object) {
        return Ok(E_INVALIDARG);
    }
    Ok(S_OK)
}

/// RoGetAgileReference captures a host object in an agile-reference object.
pub(crate) fn ro_get_agile_reference(
    context: &mut ServiceContext<'_>,
    options: u32,
    iid_address: u64,
    object: u64,
    output: u64,
) -> Outcome<i32> {
    if output == 0 {
        return Ok(E_POINTER);
    }
    context.memory.write_u64(output, 0).map_err(fault)?;
    if options > 1 || iid_address == 0 || object == 0 {
        return Ok(E_INVALIDARG);
    }
    let iid = read_guid(context.memory, iid_address)?;
    let canonical = {
        let mut ext = ext(context.state);
        let Some(entry) = ext.objects.get(&object) else {
            return Ok(E_INVALIDARG);
        };
        let canonical = entry.owner.unwrap_or(object);
        let Some(target) = ext.objects.get_mut(&canonical) else {
            return Ok(E_INVALIDARG);
        };
        if !supported(target.kind, &iid) {
            return Ok(E_NOINTERFACE);
        }
        target.references = match target.references.checked_add(1) {
            Some(value) => value,
            None => return Ok(E_OUTOFMEMORY),
        };
        canonical
    };
    let agile = allocate_object(
        context.state,
        context.memory,
        Kind::AgileReference,
        Data::AgileReference {
            target: canonical,
            iid,
        },
    )?;
    if agile == 0 {
        let _ = release_object(context.state, context.memory, canonical);
        return Ok(E_OUTOFMEMORY);
    }
    context.memory.write_u64(output, agile).map_err(fault)?;
    Ok(S_OK)
}
