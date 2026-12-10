fn new_empty_root(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let iid = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if read_iid(m, iid)? != Some(EMPTY_ROOT) {
        return Ok(NO_INTERFACE);
    }
    // PHOENIX_NATIVE_BATCH_V10: permit the same bounded RTS0 payload as
    // the serializer, plus the canonical 44-byte DXBC envelope.
    if a.rdx > 1
        || a.r8 == 0
        || !(16..=(crate::root_signature_codec::MAX_PAYLOAD as u64 + 44)).contains(&a.r9)
    {
        if std::env::var_os("XENORA_ROOT_SIGNATURE_TRACE").is_some() {
            eprintln!(
                "[PHOENIX-V10-ROOT] rejected envelope bytes={} node={}",
                a.r9, a.rdx
            );
        }
        return Ok(UNSUPPORTED);
    }
    let mut raw = vec![0u8; a.r9 as usize];
    m.read_bytes(a.r8, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let model = if raw.len() >= 44
        && &raw[..4] == b"DXBC"
        && read32(&raw, 20) == 1
        && read32(&raw, 24) as usize == raw.len()
        && read32(&raw, 28) == 1
        && read32(&raw, 32) == 36
        && &raw[36..40] == b"RTS0"
        && read32(&raw, 40) as usize == raw.len() - 44
    {
        let Ok(model) = crate::root_signature_codec::RootSignature::decode_rts0(&raw[44..]) else {
            return Ok(INVALID);
        };
        if super::d3d_root_blob::container(&model).ok().as_deref() != Some(raw.as_slice()) {
            return Ok(INVALID);
        }
        model
    } else if &raw[..4] == b"RTS0" {
        let Ok(model) = crate::root_signature_codec::RootSignature::decode_rts0(&raw) else {
            return Ok(INVALID);
        };
        model
    } else {
        return Ok(UNSUPPORTED);
    };

    if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
        eprintln!(
            "[CXCIV-root] node={:#x} bytes={} model={model:?}",
            a.rdx, a.r9
        );
    }

    // CXCVII: admit the documented SM 6.6 direct heap-indexing flags the
    // observed signature carries. The codec's structural validation already
    // bounded the field to 0x0fff; this policy rejects the bits nothing
    // public or observed names. Admission covers object creation only:
    // direct heap indexing from executing shaders is unsupported.
    if model.flags & !crate::graphics::ADMITTED_ROOT_SIGNATURE_FLAGS != 0 {
        if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
            eprintln!("[CXCIV-root-reject] flags={:#x}", model.flags);
        }
        return Ok(UNSUPPORTED);
    }
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device) else {
        return Ok(INVALID);
    };
    if d.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let dev_handle = d.handle;
    if model.parameters.is_empty() && model.static_samplers.is_empty() {
        let Some(ptr) = allocate(
            m,
            &mut o,
            Kind::EmptyRoot,
            GraphicsHandle::NULL,
            Some(a.rcx),
            vt,
        )?
        else {
            return Ok(OUT_OF_MEMORY);
        };
        m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
        return Ok(0);
    }
    let mut g = state.graphics.lock().unwrap();

    let h = match g.create_com_root_signature_model(dev_handle, model) {
        Ok(h) => h,
        Err(error) => {
            if std::env::var_os("XENORA_CXCIV_GRAPHICS_CONTRACT").is_some() {
                eprintln!("[CXCIV-root-reject] {error:?}");
            }
            return Ok(UNSUPPORTED);
        }
    };
    match allocate(m, &mut o, Kind::RootSignature, h, Some(a.rcx), vt) {
        Ok(Some(ptr)) => {
            m.write_u64(out, ptr).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.destroy_root_signature(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
