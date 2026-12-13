fn object_set_name(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    if !objects.lock().unwrap().0.contains_key(&a.rcx) {
        return Err(FAULT);
    }
    if a.rdx != 0 {
        for i in 0..256u64 {
            let ch = m.read_u16(a.rdx + i * 2).map_err(ExitReason::MemoryFault)?;
            if ch == 0 {
                break;
            }
        }
    }
    Ok(0)
}

fn child_get_device(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r8 == 0 {
        return Ok(INVALID);
    }
    m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
    let Some(iid) = read_iid(m, a.rdx)? else {
        return Ok(INVALID);
    };
    if !is_device_iid(&iid) && iid != UNKNOWN {
        return Ok(NO_INTERFACE);
    }
    let mut o = objects.lock().unwrap();
    let Some(obj) = o.0.get(&a.rcx) else {
        return Err(FAULT);
    };
    let device_ptr = match obj.kind {
        Kind::List => list_device(&o, a.rcx).ok_or(FAULT)?,
        Kind::Device => return Ok(INVALID),
        _ => obj.parent.ok_or(FAULT)?,
    };
    let dev = o.0.get_mut(&device_ptr).ok_or(FAULT)?;
    if dev.kind != Kind::Device {
        return Err(FAULT);
    }
    let Some(next) = dev.references.checked_add(1) else {
        return Ok(OUT_OF_MEMORY);
    };
    dev.references = next;
    m.write_u64(a.r8, device_ptr)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn device_check_feature_support(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !objects
        .lock()
        .unwrap()
        .0
        .get(&a.rcx)
        .is_some_and(|x| x.kind == Kind::Device)
    {
        return Err(FAULT);
    }
    if a.r8 == 0 {
        return Ok(INVALID);
    }
    let feature = a.rdx as u32;
    let size = a.r9 as u32;
    match feature {
        // D3D12_FEATURE_D3D12_OPTIONS (60 bytes: fifteen u32 fields,
        // DoublePrecisionFloatShaderOps through ResourceHeapTier).
        // The documented size is 60; Xenora's older synthetic fixtures
        // passed 64, so 64 stays accepted but only the documented 60
        // bytes are written (the old code wrote a sixteenth word past
        // the caller's struct). Words: double ops, OM logic op,
        // min precision, tiled-resources tier, resource-binding tier,
        // PS stencil ref, typed UAV load, ROVs, conservative
        // rasterization tier, max GPU VA bits per resource (40,
        // consistent with feature 6 below), 64KB swizzle, cross-node
        // tier, cross-adapter row-major, VP/RT array index, heap tier.
        0 => {
            if size != 60 && size != 64 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 60).map_err(ExitReason::MemoryFault)?;
            let opts: [u32; 15] = [1, 1, 2, 3, 3, 1, 1, 1, 3, 40, 0, 0, 0, 0, 1];
            let mut buf = [0u8; 60];
            for (i, w) in opts.iter().enumerate() {
                buf[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_ARCHITECTURE (16 bytes)
        1 => {
            if size != 16 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 16];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&buf, 0) != 0 {
                return Ok(INVALID);
            }
            buf[4..8].copy_from_slice(&0u32.to_le_bytes()); // TileBasedRenderer = FALSE
            buf[8..12].copy_from_slice(&1u32.to_le_bytes()); // UMA = TRUE
            buf[12..16].copy_from_slice(&1u32.to_le_bytes()); // CacheCoherentUMA = TRUE
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_FEATURE_LEVELS (24 bytes)
        2 => {
            if size != 24 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 24];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let count = read32(&buf, 0) as usize;
            let requested_ptr = read64(&buf, 8);
            if count == 0 || count > 32 || requested_ptr == 0 {
                return Ok(INVALID);
            }
            let mut best = None;
            for i in 0..count {
                let lvl = m
                    .read_u32(requested_ptr + i as u64 * 4)
                    .map_err(ExitReason::MemoryFault)?;
                if matches!(
                    lvl,
                    0x9100
                        | 0x9200
                        | 0x9300
                        | 0xa000
                        | 0xa100
                        | 0xb000
                        | 0xb100
                        | 0xc000
                        | 0xc100
                        | 0xc200
                ) {
                    best = Some(best.map_or(lvl, |prev: u32| prev.max(lvl)));
                }
            }
            let Some(highest) = best else {
                return Ok(UNSUPPORTED);
            };
            m.write_u32(a.r8 + 16, highest)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_FORMAT_SUPPORT (12 bytes)
        3 => {
            if size != 12 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 12];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let fmt = read32(&buf, 0);
            let (s1, s2): (u32, u32) = match fmt {
                28 | 29 | 87 | 91 => (0x0000_ffff, 0x0000_00ff),
                71 => (0x0000_00f3, 0),
                40 | 45 => (0x0000_40f3, 0),
                42 | 57 => (0x0000_0013, 0),
                _ => (0, 0),
            };
            buf[4..8].copy_from_slice(&s1.to_le_bytes());
            buf[8..12].copy_from_slice(&s2.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS (16 bytes)
        4 => {
            if size != 16 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 16];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            let sample_count = read32(&buf, 4);
            let quality_levels = if sample_count == 1 { 1u32 } else { 0u32 };
            m.write_u32(a.r8 + 12, quality_levels)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_FORMAT_INFO (8 bytes: Format in/out, PlaneCount
        // u8 in the second word). Every format this device admits is
        // single-plane (see the FORMAT_SUPPORT arm); planar formats
        // are not admitted, so an unknown/out-of-range format keeps
        // the unsupported answer instead of a guessed plane count.
        5 => {
            if size != 8 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
            let fmt = m.read_u32(a.r8).map_err(ExitReason::MemoryFault)?;
            if !(1..=115).contains(&fmt) {
                return Ok(UNSUPPORTED);
            }
            m.write_u8(a.r8 + 4, 1).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT (8 bytes:
        // MaxGPUVirtualAddressBitsPerResource, PerProcess). Forty
        // bits per resource matches the value the OPTIONS arm above
        // already advertises; per process is the same mock bound.
        6 => {
            if size != 8 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8, 40).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8 + 4, 40).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_ROOT_SIGNATURE (4 bytes: HighestVersion in/out).
        // The in/out word names the highest version to check; on
        // output the driver writes the highest version it actually
        // supports, never above the request. Xenora's root-signature
        // codec carries version 1 (RTS0), so clamp to 1.
        12 => {
            if size != 4 {
                return Ok(INVALID);
            }
            let requested = m.read_u32(a.r8).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8, requested.min(1))
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_SHADER_MODEL (4 bytes)
        7 => {
            if size != 4 {
                return Ok(INVALID);
            }
            let requested = m.read_u32(a.r8).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8, requested.min(0x66))
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS1 (24 bytes)
        8 => {
            if size != 24 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 24).map_err(ExitReason::MemoryFault)?;
            let vals: [u32; 6] = [1, 32, 64, 1024, 1, 1];
            let mut buf = [0u8; 24];
            for (i, v) in vals.iter().enumerate() {
                buf[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS2 (8 bytes: DepthBoundsTestSupported,
        // ProgrammableSamplePositionsTier). Depth-bounds recording
        // exists on the console list surface, so the test is
        // supported; programmable sample positions are not (tier 0).
        18 => {
            if size != 8 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 8).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8, 1).map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r8 + 4, 0).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS3 (20 bytes: copy-queue timestamp
        // queries, fully-typed format casting, immediate-write flags,
        // view-instancing tier, barycentrics). Timestamp frequency is
        // answered for every queue kind here, so copy-queue timestamp
        // queries read supported; the rest are honestly unsupported
        // (zero) rather than a failed query the caller must special-case.
        21 => {
            if size != 20 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 20).map_err(ExitReason::MemoryFault)?;
            let mut buf = [0u8; 20];
            buf[0..4].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_EXISTING_HEAPS (4 bytes: Supported). Xenora
        // has no existing-system-memory heap creation, so the
        // documented offline answer is S_OK with Supported = FALSE.
        22 => {
            if size != 4 {
                return Ok(INVALID);
            }
            m.write_u32(a.r8, 0).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_ARCHITECTURE1 (20 bytes)
        16 => {
            if size != 20 {
                return Ok(INVALID);
            }
            let mut buf = [0u8; 20];
            m.read_bytes(a.r8, &mut buf)
                .map_err(ExitReason::MemoryFault)?;
            if read32(&buf, 0) != 0 {
                return Ok(INVALID);
            }
            buf[4..8].copy_from_slice(&0u32.to_le_bytes());
            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
            buf[12..16].copy_from_slice(&1u32.to_le_bytes());
            buf[16..20].copy_from_slice(&0u32.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        // D3D12_FEATURE_D3D12_OPTIONS4 (12 bytes)
        23 => {
            if size != 12 {
                return Ok(INVALID);
            }
            m.check_write(a.r8, 12).map_err(ExitReason::MemoryFault)?;
            let mut buf = [0u8; 12];
            buf[8..12].copy_from_slice(&1u32.to_le_bytes());
            m.write_bytes(a.r8, &buf).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        _ => Ok(UNSUPPORTED),
    }
}
