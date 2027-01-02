// CXXVIII: bounded seven-argument console placed-buffer ABI.
// Treat undefined buffer layout as COMMON in the software state tracker.
// Preserve the observed descriptor; native Xbox cache flags and GPU writes
// into borrowed guest pages are not implemented by this admission path.
const CXXVIII_MAX_PLACED: usize = 192 * 1024 * 1024;
// PHOENIX_V71_PLACED_BUDGET: guest warmup legitimately places >256 MiB
// before any draw (rerun #41 diagnostic: 304 MiB at failure); the cap is a
// runaway guard, and shadow allocation failure still fails cleanly.
const CXXVIII_MAX_PLACED_TOTAL: usize = 4 * 1024 * 1024 * 1024;

// V36.8: native resource metadata, not an assertion about console swizzle.
fn phoenix_v368_placed_shape(raw: &[u8; 64], cv: &[u8; 20], layout: u64) -> Option<(u64, bool)> {
    let fmt = read32(raw, 32);
    let flags = read32(raw, 48);
    let depth = matches!(fmt, 19 | 20);
    let levels = u32::from(read16(raw, 30));
    let longest = read64(raw, 16).max(u64::from(read32(raw, 24)));
    let color_chain = fmt == 28 && flags == 0x300005 && read32(raw, 44) == 0
        && (2..=64 - longest.leading_zeros()).contains(&levels);
    // PHOENIX_V70_PLACED_GENERAL: initial-state/layout values observed from
    // the guest are 3 and 6; extension word 56 must be zero (word 60 may
    // carry the same opaque extension byte as allocation-info descs).
    if read32(raw, 0) != 3
        || read64(raw, 8) != 0
        || read16(raw, 28) != 1
        || (levels != 1 && !color_chain)
        || read32(raw, 36) != 1
        || read32(raw, 40) != 0
        || !matches!(read32(raw, 44), 0 | 0x100)
        || !matches!(layout, 3 | 6)
        || raw[56..60].iter().any(|&b| b != 0)
    {
        return None;
    }
    if !(1..=4096).contains(&read64(raw, 16)) || !(1..=4096).contains(&read32(raw, 24)) {
        return None;
    }
    if depth {
        // PHOENIX_V70_DEPTH_FLAGS: guest depth descs carry opaque Xbox
        // bits 23+26 (observed 0x04800002, rerun #33); interpret only the
        // D3D12 depth-stencil bit like the color branch's extension mask.
        if flags & !0x04F00007 != 0 || flags & 2 == 0 || read32(cv, 0) != 20 {
            return None;
        }
        let z = f32::from_bits(read32(cv, 4));
        if !z.is_finite() || !(0.0..=1.0).contains(&z) {
            return None;
        }
    } else {
        // Color formats sized by the standard model below: optimized-clear
        // word must name the resource format, clear components finite, and
        // flags limited to RT/UAV plus the observed Xbox extension bits.
        // PHOENIX_V70_PLACED_FLAGS: Xbox extension flag bits 20-23 are
        // opaque (observed 0x300000 on fmt10/42 descs, 0xC00000 on the
        // fmt10 1280x720 and fmt62 descs in reruns #29); only the D3D12
        // bits 0-2 are interpreted here.
        if flags & !0xF00007 != 0 || flags & 1 == 0 || read32(cv, 0) != fmt {
            return None;
        }
        if (1..=4).any(|i| !f32::from_bits(read32(cv, 4 * i)).is_finite()) {
            return None;
        }
    }
    let base: &[u8; 56] = raw[..56].try_into().ok()?;
    let (size, align) = if read32(raw, 44) == 0x100 {
        super::xg_linear_computer::linear_attachment_allocation(base)?
    } else {
        phoenix_v11_shape(base)?
    };
    if align != 65536 || size == 0 || size > 128 * 1024 * 1024 {
        return None;
    }
    Some((size, depth))
}
#[cfg(test)]
#[test]
fn linear_color_placement_accounts_for_padded_rows() {
    let mut raw = [0u8; 64];
    let mut clear = [0u8; 20];
    for (offset, value) in [(0, 3u32), (16, 1), (24, 1), (28, 0x10001),
                            (32, 2), (36, 1), (44, 0x100), (48, 0x300001)] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    clear[0] = 2;
    assert_eq!(phoenix_v368_placed_shape(&raw, &clear, 6), Some((65536, false)));
    // 257 rows of 16 bytes occupy 257 * 256 bytes, crossing a page.
    raw[24..28].copy_from_slice(&257u32.to_le_bytes());
    assert_eq!(phoenix_v368_placed_shape(&raw, &clear, 3), Some((131072, false)));
    clear[0] = 28;
    assert!(phoenix_v368_placed_shape(&raw, &clear, 3).is_none());
    clear[0] = 2;
    raw[48] = 2;
    assert!(phoenix_v368_placed_shape(&raw, &clear, 3).is_none());
}

#[cfg(test)]
#[test]
fn phoenix_v36_8_placed_shape() {
    let mut r = [0u8; 64];
    let mut cv = [0u8; 20];
    for (o, v) in [
        (0, 3u32),
        (16, 3840),
        (24, 2160),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (48, 0x00300001),
    ] {
        r[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    cv[..4].copy_from_slice(&65u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&r, &cv, 6),
        Some((8323072, false))
    );
    // PHOENIX_V70_PLACED_GENERAL: layout 3 is the other observed initial
    // state; unobserved layouts still reject.
    assert_eq!(
        phoenix_v368_placed_shape(&r, &cv, 3),
        Some((8323072, false))
    );
    assert!(phoenix_v368_placed_shape(&r, &cv, 0).is_none());
    assert!(phoenix_v368_placed_shape(&r, &cv, 4).is_none());
    let mut chain = r;
    for (offset, value) in [(16, 512u32), (24, 512), (28, 0x60001), (32, 28), (48, 0x300005)] {
        chain[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut clear = [0; 20];
    clear[0] = 28;
    assert_eq!(phoenix_v368_placed_shape(&chain, &clear, 3), Some((0x160000, false)));
    for levels in [0, 11] {
        chain[30] = levels;
        assert!(phoenix_v368_placed_shape(&chain, &clear, 3).is_none());
    }
    // Guest color desc class: fmt10, flags 0x300005, extension byte at 63.
    let mut g = r;
    for (o, v) in [(32, 10u32), (48, 0x300005)] {
        g[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    g[63] = 1;
    let mut gcv = cv;
    gcv[..4].copy_from_slice(&10u32.to_le_bytes());
    assert_eq!(
        phoenix_v368_placed_shape(&g, &gcv, 3),
        Some((66387968, false))
    );
    cv[..4].copy_from_slice(&28u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&r, &cv, 6).is_none());
    cv[..4].copy_from_slice(&20u32.to_le_bytes());
    r[32..36].copy_from_slice(&19u32.to_le_bytes());
    r[48..52].copy_from_slice(&2u32.to_le_bytes());
    assert!(phoenix_v368_placed_shape(&r, &cv, 6).is_some_and(|(_, z)| z));
}

// PHOENIX_V79_PLACED_LINEAR: the guest places a clear-less 2D texture whose
// descriptor layout word is 0x100 (console layout mode 0, linear; the same
// word phoenix_v11_shape already sizes for allocation-info, matching the
// palmetto slot-70 acceptance of layouts 0/1/0x100 as linear) with flags
// 0x300000 (Xbox extension bits only, no RT/DS/UAV bits) and initial layout
// r9 3 or 6 (the guest-observed values the sibling branches above accept).
// It fell through every texture branch (0x102/UAV for 256B_D, clear+RT for
// V36.8) into the buffer fallthrough, which mislabels any r9 != u32::MAX as
// "initial-layout". Admission mirrors the 256B_D clear==0 branch: the format
// rides in clear[0..4] for the placement factory, sizing stays with
// phoenix_v11_shape, and unobserved flag/layout combinations still reject.
fn phoenix_v79_placed_linear_0x100_shape(raw: &[u8; 64], layout: u64) -> bool {
    let flags = read32(raw, 48);
    read32(raw, 0) == 3
        && read32(raw, 36) == 1
        && read32(raw, 44) == 0x100
        && matches!(layout, 3 | 6)
        && (1..=4096).contains(&read64(raw, 16))
        && (1..=4096).contains(&u64::from(read32(raw, 24)))
        && flags & !0x300007 == 0
        && flags & 7 == 0
        && !matches!(read32(raw, 32), 19 | 20)
        && raw[56..60].iter().all(|&b| b == 0)
}
#[cfg(test)]
#[test]
fn phoenix_v79_placed_linear_0x100_gate() {
    // Exact pe-barrierfix1 witness: fmt65 2048x2048, layout word 0x100,
    // flags 0x300000, r9=6 (and the 1024x1024 retry). Sizing for this desc
    // is already covered by phoenix_v11_layout_0x100_linear_a8_shape.
    let mut r = [0u8; 64];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (44, 0x100),
        (48, 0x300000),
    ] {
        r[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert!(phoenix_v79_placed_linear_0x100_shape(&r, 6));
    assert!(phoenix_v79_placed_linear_0x100_shape(&r, 3));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, 0));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, 4));
    assert!(!phoenix_v79_placed_linear_0x100_shape(&r, u32::MAX as u64));
    // The 0x102 and layout-0 classes stay owned by their existing branches.
    let mut other = r;
    other[44..48].copy_from_slice(&0x102u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&other, 6));
    other.copy_from_slice(&r);
    other[44..48].copy_from_slice(&0u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&other, 6));
    // Any usage bit (RT/DS/UAV) or depth format is outside the witness class.
    for (o, v) in [
        (48, 0x300001u32),
        (48, 0x300002),
        (48, 0x300004),
        (32, 19),
        (32, 20),
        (36, 4),
        (0, 1),
    ] {
        let mut bad = r;
        bad[o..o + 4].copy_from_slice(&v.to_le_bytes());
        assert!(
            !phoenix_v79_placed_linear_0x100_shape(&bad, 6),
            "offset {o} value {v:#x}"
        );
    }
    let mut bad = r;
    bad[56] = 1;
    assert!(!phoenix_v79_placed_linear_0x100_shape(&bad, 6));
    let mut bad = r;
    bad[16..20].copy_from_slice(&4097u32.to_le_bytes());
    assert!(!phoenix_v79_placed_linear_0x100_shape(&bad, 6));
}

#[cfg(test)]
#[test]
fn phoenix_v79_placed_linear_0x100_wave38_witness() {
    // pe-wave38.log rejects of this class (lines 625408, 625430, 1150802)
    // returned rax=0x887a0004 via buffer fallthrough below. Pin that
    // code's meaning: DXGI_ERROR_UNSUPPORTED is a FAILED(hr) result (severity
    // bit set), not S_FALSE success, and `out` is zeroed before it is returned.
    assert_eq!(UNSUPPORTED, 0x887a_0004);
    assert_ne!(UNSUPPORTED & 0x8000_0000, 0);
    // Third witness, not covered by the fmt65 gate test above: fmt41
    // 128x72 with a seven-mip chain, layout word 0x100, flags 0x300000, r9=6.
    let mut r = [0u8; 64];
    for (o, v) in [
        (0, 3u32),
        (24, 72),
        (28, 0x0007_0001),
        (32, 41),
        (36, 1),
        (44, 0x100),
        (48, 0x300000),
    ] {
        r[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    r[16..24].copy_from_slice(&128u64.to_le_bytes());
    assert!(phoenix_v79_placed_linear_0x100_shape(&r, 6));
    let base: &[u8; 56] = r[..56].try_into().unwrap();
    assert_eq!(phoenix_v11_shape(base), Some((65536, 65536)));
}

fn cxxviii_create_placed_resource_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let clear = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 || a.rdx == 0 || a.r8 == 0 || iid == 0 {
        return Ok(INVALID);
    }
    let end = out.checked_add(8).ok_or(FAULT)?;
    let overlaps = |p: u64, n: u64| p.checked_add(n).is_none_or(|stop| out < stop && p < end);
    if overlaps(a.r8, 64) || overlaps(iid, 16) || (clear != 0 && overlaps(clear, 20)) {
        return Ok(INVALID);
    }
    let mut raw = [0u8; 64];
    m.read_bytes(a.r8, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    let width = read64(&raw, 16);
    // CXXIX: log the live descriptor rather than reconstructing stack bytes.
    if enabled {
        let words: Vec<u32> = (0..16).map(|i| read32(&raw, i * 4)).collect();
        eprintln!(
            "[phoenix-cxxix] placed args clear={clear:#x} iid_ptr={iid:#x} iid={requested:02x?} out={out:#x} words={words:08x?}"
        );
    }
    let volume = if read32(&raw, 0) == 4 {
        let base: &[u8; 56] = raw[..56].try_into().unwrap();
        tiled_volume_allocation(base).filter(|_| {
            clear == 0 && a.r9 == 3 && read32(&raw, 48) == 0x300004
                && raw[56..] == [0; 8]
                && (volume_payload(base).is_some()
                    || (read32(base, 32) != 34
                        && crate::graphics::tiled_view_block(read32(base, 32)).is_some())
                    || (read32(base, 32) == 34 && read64(base, 8) == 0
                        && width == 30 && read32(base, 24) == 17 && read16(base, 28) == 32))
        })
    } else {
        None
    };
    let linear_1d = read32(&raw, 0) == 2 && read64(&raw, 8) == 0 && width == 4096
        && read32(&raw, 24) == 1 && read32(&raw, 28) == 0x10001
        && read32(&raw, 32) == 41 && read64(&raw, 36) == 1
        && read32(&raw, 44) == 0x100 && read32(&raw, 48) == 0x300004
        && clear == 0 && a.r9 == 3 && raw[56..] == [0; 8];
    let texture = if linear_1d {
        phoenix_v11_shape(raw[..56].try_into().unwrap())
    } else {
        volume
    };
    let span = texture.map_or(width, |(size, _)| size);
    if overlaps(a.rdx, span) {
        return Ok(INVALID);
    }
    let mut o = objects.lock().unwrap();
    for &p in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
        if overlaps(p, size as u64) {
            return Ok(INVALID);
        }
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if !enabled {
        eprintln!("[phoenix-cxxix] placed rejected reason=disabled");
        return Ok(UNSUPPORTED);
    }
    if requested != Some(RESOURCE) {
        return Ok(NO_INTERFACE);
    }
    let flags = read32(&raw, 48);
    // +4 is ABI alignment padding between Dimension and Alignment.
    // The caller need not initialize it. Keep the meaningful fields and
    // still-unknown console extension bytes strictly validated.
    // PHOENIX_FIRST_LIGHT_V13: classify the live multisampled resource request.
    // This preflight does not create an object or modify backing pages.
    if read32(&raw, 0) == 3 && read32(&raw, 36) > 1 {
        let result = phoenix_v13_msaa_placed_preflight(&raw, clear, a.rdx, a.r9, m);
        // One sparse-backing scan serves the V15 census log and the V16
        // admission test below; both are pure reads of the same span.
        let sparse = match &result {
            Ok((size, ..)) => m.clxxvii_sparse_backing(a.rdx, *size),
            Err(_) => None,
        };
        eprintln!(
            "[PHOENIX-V13-MSAA-PLACED] base={:#x} layout={:#x} fmt={} flags={:#x} result={result:?}",
            a.rdx,
            a.r9,
            read32(&raw, 32),
            flags
        );
        // PHOENIX_FIRST_LIGHT_V14: map census, not allocation admission.
        if let Ok((size, _, _, _, false)) = result {
            let pages = size.div_ceil(65536);
            if pages <= 16384 {
                let mut missing = 0u64;
                let mut first = None;
                for i in 0..pages {
                    let p = a.rdx.checked_add(i * 65536).ok_or(FAULT)?;
                    if !m.cxxviii_is_physical_span(p, 65536) {
                        missing += 1;
                        if first.is_none() {
                            first = Some(p);
                        }
                    }
                }
                eprintln!(
                    "[PHOENIX-V14-MSAA-MAP] pages={pages} missing={missing} first_missing={first:?}"
                );
                eprintln!(
                    "[PHOENIX-V15-MSAA-BACKING] base={:#x} bytes={size:#x} physical_pages={} sparse={sparse:?} layout={:#x}",
                    a.rdx,
                    pages - missing,
                    a.r9
                );
                // Sparse allocation provenance is not a native texture or lifetime token.
                // Do not remap the VA or publish a texture object before alias/coherence support.
            }
        }
        if std::env::var_os("XENORA_PHOENIX_V16_MSAA").is_some_and(|v| v == "1") {
            if let Ok((size, _, fmt, clear_fmt, physical)) = result {
                // Only the witnessed 4x 2D RT/DS shape and shader-resource
                // initial layout; no invented swizzle or CPU alias contents.
                if (physical || sparse.is_some())
                    && a.r9 == 6
                    && read16(&raw, 28) == 1
                    && read16(&raw, 30) == 1
                    && read32(&raw, 36) == 4
                    && raw[56..].iter().all(|&b| b == 0)
                    && clear != 0
                    && matches!((fmt, clear_fmt, flags), (28, 28, 1) | (19, 20, 2))
                {
                    if overlaps(a.rdx, size) || overlaps(clear, 20) {
                        return Ok(INVALID);
                    }
                    let mut cv = [0u8; 20];
                    m.read_bytes(clear, &mut cv)
                        .map_err(ExitReason::MemoryFault)?;
                    let Some(dev) =
                        o.0.get(&a.rcx)
                            .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
                    else {
                        return Ok(INVALID);
                    };
                    let dev = dev.handle;
                    let vt = o.2.clone();
                    if vt.len() < 12 {
                        return Err(FAULT);
                    }
                    let desc = crate::graphics::PhoenixV16MsaaDesc {
                        base: a.rdx,
                        bytes: size,
                        width: usize::try_from(width).map_err(|_| FAULT)?,
                        height: read32(&raw, 24) as usize,
                        samples: 4,
                        mip_levels: 1,
                        depth: fmt == 19,
                        clear: cv,
                    };
                    let mut g = state.graphics.lock().unwrap();
                    let h = match g.create_phoenix_v16_msaa(dev, desc) {
                        Ok(h) => h,
                        Err(e) => {
                            eprintln!("[PHOENIX-V16-MSAA] native placement refused: {e:?}");
                            return Ok(UNSUPPORTED);
                        }
                    };
                    raw[4..8].fill(0);
                    raw[52..56].fill(0);
                    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                        Ok(Some(ptr)) => {
                            let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                            obj.cxxviii_placed_desc = Some(raw);
                            obj.resource = Some(ResourceInfo {
                                bytes: size as usize,
                                upload: None,
                                dimension: ResourceDimension::Texture2D,
                                width,
                                height: read32(&raw, 24),
                                mip_levels: 1,
                                format: fmt,
                                initial_state: 0xc0,
                                flags,
                                device_ptr: a.rcx,
                                maps: 0,
                            });
                            if let Err(e) = m.write_u64(out, ptr) {
                                g.destroy_resource(h).map_err(|_| FAULT)?;
                                o.0.remove(&ptr);
                                o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                                m.release_heap_allocation(PROCESS_HEAP, ptr);
                                return Err(ExitReason::MemoryFault(e));
                            }
                            eprintln!(
                                "[PHOENIX-V16-MSAA] native resource={ptr:#x} base={:#x} bytes={size:#x} fmt={fmt} samples=4; rendering not yet connected",
                                a.rdx
                            );
                            return Ok(0);
                        }
                        r => {
                            g.destroy_resource(h).map_err(|_| FAULT)?;
                            return match r {
                                Err(e) => Err(e),
                                _ => Ok(OUT_OF_MEMORY),
                            };
                        }
                    }
                }
            }
        }
        return Ok(UNSUPPORTED);
    }

    // PHOENIX_V70_PLACED_256BD: the guest's SW_256B_D (layout 0x102) UAV
    // texture is placed with NO optimized clear value (clear == 0), so the
    // V36.8 branch below cannot admit it; rerun #21 asserts in the guest
    // after this rejection. Admit the bounded observed shape class through
    // phoenix_v11_shape sizing: 2D, single sample, one mip (enforced by the
    // SW_256B_D shape), layout word 0x102, UAV-class flags (observed
    // 0x300004), initial layout 3 (or 6, the other guest-observed value),
    // word 56 zero. The format rides in clear[0..4] because the placement
    // factory selects single-sample formats from that word when no
    // optimized clear is present; no clear is performed. Guest-backing
    // bytes are console-tiled; detile-on-upload for sampled reads remains
    // a separate classified gap.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && clear == 0
        && read32(&raw, 0) == 3
        && read32(&raw, 36) == 1
        && read32(&raw, 44) == 0x102
        && matches!(a.r9, 3 | 6)
        && (1..=4096).contains(&width)
        && (1..=4096).contains(&u64::from(read32(&raw, 24)))
        && flags & !0x300007 == 0
        && flags & 4 != 0
        && raw[56..60].iter().all(|&b| b == 0)
    {
        let base56: &[u8; 56] = raw[..56].try_into().unwrap();
        if let Some((size, align)) = phoenix_v11_shape(base56)
            .filter(|(size, align)| *align == 65536 && *size > 0 && *size <= 128 * 1024 * 1024)
        {
            if a.rdx % 65536 != 0
                || overlaps(a.rdx, size)
                || (!m.cxxviii_is_physical_span(a.rdx, size)
                    && m.clxxvii_sparse_backing(a.rdx, size).is_none())
            {
                eprintln!(
                    "[sparse-contract] placed-256b-reject base={:#x} bytes={size:#x} aligned64k={} overlaps_out={} physical={} sparse_backing={}",
                    a.rdx,
                    a.rdx % 65536 == 0,
                    overlaps(a.rdx, size),
                    m.cxxviii_is_physical_span(a.rdx, size),
                    m.clxxvii_sparse_backing(a.rdx, size).is_some()
                );
                return Ok(INVALID);
            }
            let Some(dev) =
                o.0.get(&a.rcx)
                    .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
            else {
                return Ok(INVALID);
            };
            let dev = dev.handle;
            let vt = o.2.clone();
            if vt.len() < 12 {
                return Err(FAULT);
            }
            let format = read32(&raw, 32);
            let height = read32(&raw, 24);
            // PHOENIX_V70_PLACED_256BD_MIPS: rerun #25 placed an fmt26
            // five-mip chain; resolve the level count as the allocation
            // model does (0 = full chain) and create a mipmapped texture.
            let mips_field = u32::from(read16(&raw, 30));
            let natural = 64 - width.max(u64::from(height)).leading_zeros();
            let levels = if mips_field == 0 { natural } else { mips_field };
            let mut cv = [0u8; 20];
            cv[..4].copy_from_slice(&format.to_le_bytes());
            let desc = crate::graphics::PhoenixV16MsaaDesc {
                base: a.rdx,
                bytes: size,
                width: width as usize,
                height: height as usize,
                samples: 1,
                mip_levels: levels,
                depth: false,
                clear: cv,
            };
            let mut g = state.graphics.lock().unwrap();
            let h = match g.create_phoenix_v16_msaa(dev, desc) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[PHOENIX-V70-PLACED-256BD-REJECT] native={e:?}");
                    return Ok(UNSUPPORTED);
                }
            };
            raw[4..8].fill(0);
            raw[52..56].fill(0);
            match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                Ok(Some(ptr)) => {
                    let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                    obj.cxxviii_placed_desc = Some(raw);
                    obj.resource = Some(ResourceInfo {
                        bytes: size as usize,
                        upload: None,
                        dimension: ResourceDimension::Texture2D,
                        width,
                        height,
                        mip_levels: u16::try_from(levels).unwrap_or(u16::MAX),
                        format,
                        initial_state: 0xc0,
                        flags,
                        device_ptr: a.rcx,
                        maps: 0,
                    });
                    if let Err(e) = m.write_u64(out, ptr) {
                        g.destroy_resource(h).map_err(|_| FAULT)?;
                        o.0.remove(&ptr);
                        o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                        m.release_heap_allocation(PROCESS_HEAP, ptr);
                        return Err(ExitReason::MemoryFault(e));
                    }
                    eprintln!(
                        "[PHOENIX-V70-PLACED-256BD] object={ptr:#x} dxgi={format} bytes={size} samples=1 mips={levels} layout=0x102 native=true; no optimized clear"
                    );
                    return Ok(0);
                }
                other => {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    return match other {
                        Err(e) => Err(e),
                        _ => Ok(OUT_OF_MEMORY),
                    };
                }
            }
        }
    }

    // PHOENIX_V79_PLACED_LINEAR_0X100: clear-less linear-layout (word 0x100)
    // sibling of the 256B_D branch above for the pe-barrierfix1 witness
    // (fmt65 2048x2048/1024x1024, flags 0x300000, r9=6). Same env gate,
    // sizing (phoenix_v11_shape, already linear-aware), backing checks and
    // factory path as 256B_D; only the layout-word/flags class differs.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && clear == 0
        && phoenix_v79_placed_linear_0x100_shape(&raw, a.r9)
    {
        let base56: &[u8; 56] = raw[..56].try_into().unwrap();
        if let Some((size, align)) = phoenix_v11_shape(base56).filter(|(size, align)| {
            *size > 0
                && *size <= 128 * 1024 * 1024
                && align.is_power_of_two()
                && *align <= 65536
        }) {
            // PHOENIX_V79_PLACED_LINEAR0X100_SUBALIGN: with XG experimental
            // on, phoenix_v11_shape sizes this class through the linear
            // surface computer, which returns alignment 0x100 — the same
            // alignment our Alloc2X service promised the guest. The old
            // align==65536 filter therefore never admitted the class and
            // the guest worker trapped on the failure path with INT3
            // (maintainer witness: fmt41 128x72/7mip at va%64K=0x800).
            // Placement now requires only the shape-promised alignment;
            // backing existence (physical span or sparse backing) and the
            // out-overlap check are unchanged and still required.
            if a.rdx % align != 0
                || overlaps(a.rdx, size)
                || (!m.cxxviii_is_physical_span(a.rdx, size)
                    && m.clxxvii_sparse_backing(a.rdx, size).is_none())
            {
                eprintln!(
                    "[sparse-contract] placed-linear0x100-reject base={:#x} bytes={size:#x} align={align:#x} aligned_shape={} aligned64k={} overlaps_out={} physical={} sparse_backing={}",
                    a.rdx,
                    a.rdx % align == 0,
                    a.rdx % 65536 == 0,
                    overlaps(a.rdx, size),
                    m.cxxviii_is_physical_span(a.rdx, size),
                    m.clxxvii_sparse_backing(a.rdx, size).is_some()
                );
                return Ok(INVALID);
            }
            let Some(dev) =
                o.0.get(&a.rcx)
                    .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
            else {
                return Ok(INVALID);
            };
            let dev = dev.handle;
            let vt = o.2.clone();
            if vt.len() < 12 {
                return Err(FAULT);
            }
            let format = read32(&raw, 32);
            let height = read32(&raw, 24);
            let mips_field = u32::from(read16(&raw, 30));
            let natural = 64 - width.max(u64::from(height)).leading_zeros();
            let levels = if mips_field == 0 { natural } else { mips_field };
            let mut cv = [0u8; 20];
            cv[..4].copy_from_slice(&format.to_le_bytes());
            let desc = crate::graphics::PhoenixV16MsaaDesc {
                base: a.rdx,
                bytes: size,
                width: width as usize,
                height: height as usize,
                samples: 1,
                mip_levels: levels,
                depth: false,
                clear: cv,
            };
            let mut g = state.graphics.lock().unwrap();
            let h = match g.create_phoenix_v16_msaa(dev, desc) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("[PHOENIX-V79-PLACED-LINEAR0X100-REJECT] native={e:?}");
                    return Ok(UNSUPPORTED);
                }
            };
            raw[4..8].fill(0);
            raw[52..56].fill(0);
            match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
                Ok(Some(ptr)) => {
                    let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                    obj.cxxviii_placed_desc = Some(raw);
                    obj.resource = Some(ResourceInfo {
                        bytes: size as usize,
                        upload: None,
                        dimension: ResourceDimension::Texture2D,
                        width,
                        height,
                        mip_levels: u16::try_from(levels).unwrap_or(u16::MAX),
                        format,
                        initial_state: 0xc0,
                        flags,
                        device_ptr: a.rcx,
                        maps: 0,
                    });
                    if let Err(e) = m.write_u64(out, ptr) {
                        g.destroy_resource(h).map_err(|_| FAULT)?;
                        o.0.remove(&ptr);
                        o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                        m.release_heap_allocation(PROCESS_HEAP, ptr);
                        return Err(ExitReason::MemoryFault(e));
                    }
                    eprintln!(
                        "[PHOENIX-V79-PLACED-LINEAR0X100] object={ptr:#x} dxgi={format} bytes={size} samples=1 mips={levels} layout=0x100 native=true; no optimized clear"
                    );
                    return Ok(0);
                }
                other => {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    return match other {
                        Err(e) => Err(e),
                        _ => Ok(OUT_OF_MEMORY),
                    };
                }
            }
        }
    }

    // V36.8: retain a real native one-sample texture, with independent host
    // layout. The optimized clear is validated metadata, not a GPU clear.
    if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1")
        && read32(&raw, 0) == 3
        && read32(&raw, 36) == 1
        && clear != 0
    {
        let mut cv = [0u8; 20];
        m.read_bytes(clear, &mut cv)
            .map_err(ExitReason::MemoryFault)?;
        if read32(&raw, 44) == 0x100 && !super::xg_linear_computer::experimental_xg_enabled() {
            return Ok(UNSUPPORTED);
        }
        let Some((size, depth)) = phoenix_v368_placed_shape(&raw, &cv, a.r9) else {
            eprintln!(
                "[PHOENIX-V36.8-PLACED-REJECT] desc={raw:02x?} clear={cv:02x?} layout={:#x}",
                a.r9
            );
            return Ok(UNSUPPORTED);
        };
        if a.rdx % 65536 != 0
            || overlaps(a.rdx, size)
            || (!m.cxxviii_is_physical_span(a.rdx, size)
                && m.clxxvii_sparse_backing(a.rdx, size).is_none())
        {
            eprintln!(
                "[sparse-contract] placed-attachment-reject base={:#x} bytes={size:#x} aligned64k={} overlaps_out={} physical={} sparse_backing={}",
                a.rdx,
                a.rdx % 65536 == 0,
                overlaps(a.rdx, size),
                m.cxxviii_is_physical_span(a.rdx, size),
                m.clxxvii_sparse_backing(a.rdx, size).is_some()
            );
            return Ok(INVALID);
        }
        let Some(dev) =
            o.0.get(&a.rcx)
                .filter(|d| d.kind == Kind::Device && d.references < u32::MAX)
        else {
            return Ok(INVALID);
        };
        let dev = dev.handle;
        let vt = o.2.clone();
        if vt.len() < 12 {
            return Err(FAULT);
        }
        let format = read32(&raw, 32);
        let height = read32(&raw, 24);
        let levels = read16(&raw, 30);
        let desc = crate::graphics::PhoenixV16MsaaDesc {
            base: a.rdx,
            bytes: size,
            width: width as usize,
            height: height as usize,
            samples: 1,
            mip_levels: u32::from(levels),
            depth,
            clear: cv,
        };
        let mut g = state.graphics.lock().unwrap();
        let h = match g.create_phoenix_v16_msaa(dev, desc) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[PHOENIX-V36.8-PLACED-REJECT] native={e:?}");
                return Ok(UNSUPPORTED);
            }
        };
        raw[4..8].fill(0);
        raw[52..56].fill(0);
        match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
            Ok(Some(ptr)) => {
                let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
                obj.cxxviii_placed_desc = Some(raw);
                obj.resource = Some(ResourceInfo {
                    bytes: size as usize,
                    upload: None,
                    dimension: ResourceDimension::Texture2D,
                    width,
                    height,
                    mip_levels: levels,
                    format,
                    initial_state: 0xc0,
                    flags,
                    device_ptr: a.rcx,
                    maps: 0,
                });
                if let Err(e) = m.write_u64(out, ptr) {
                    g.destroy_resource(h).map_err(|_| FAULT)?;
                    o.0.remove(&ptr);
                    o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                    m.release_heap_allocation(PROCESS_HEAP, ptr);
                    return Err(ExitReason::MemoryFault(e));
                }
                eprintln!(
                    "[PHOENIX-V36.8-PLACED] object={ptr:#x} dxgi={format} bytes={size} samples=1 native=true; optimized clear retained as metadata"
                );
                return Ok(0);
            }
            other => {
                g.destroy_resource(h).map_err(|_| FAULT)?;
                return match other {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }

    // PHOENIX_V79_PLACED_HR: reaching this buffer-only chain means no texture
    // branch above admitted the shape (gate, env var, sizing or native
    // creation), so `reason` names the first failed buffer check below, not
    // the root cause for a texture descriptor. Ok(UNSUPPORTED) below is the
    // guest-visible DXGI_ERROR_UNSUPPORTED (0x887A0004, FAILED(hr), not
    // S_FALSE) with `out` already zeroed above: an honest failed placement
    // the guest may handle and retry around, not a success with a null out.
    let rejection = if texture.is_some() {
        None
    } else if clear != 0 {
        Some("clear-value")
    } else if a.r9 as u32 != u32::MAX {
        Some("initial-layout")
    } else if a.rdx % 64 != 0
        && !(a.rdx % 16 == 0
            && ((flags == 4 && width > 0 && width % 16 == 0)
                || (flags == 0x20004 && width == 52))
            && std::env::var_os("XENORA_EXPERIMENTAL_UAV_ALIGN16").is_some_and(|v| v == "1"))
        && !(flags == 0 && a.rdx % 16 == 0 && width > 0 && width % 16 == 0)
        && !(a.rdx % 16 == 0
            && ((flags == 4 && matches!(width, 4 | 8 | 12 | 16 | 48))
                || (flags == 0x20004 && (width == 20 || (width > 0 && width % 16 == 0)))))
        && !(a.rdx % 32 == 0
            && ((flags == 4 && width != 0 && width % 32 == 0)
                || (flags == 0x20004 && width == 52)))
    {
        // Whole units use 16-byte alignment for 0x20004 and 32 for plain
        // UAVs. Partial-unit exceptions remain explicit.
        // All remaining buffer descriptor and backing checks still apply.
        Some("base-alignment")
    } else if read32(&raw, 0) != 1 {
        Some("dimension")
    } else if read64(&raw, 8) != 0 {
        Some("alignment")
    } else if width == 0 {
        // PHOENIX_V70_PLACED_BUFFER_SIZE: placed buffer sizes need not be
        // 64 KiB multiples (guest: 460800-byte UAV buffer, rerun #35); the
        // heap offset alignment above is what placement requires.
        Some("width")
    } else if read32(&raw, 24) != 1 {
        Some("height")
    } else if read16(&raw, 28) != 1 {
        Some("depth")
    } else if read16(&raw, 30) != 1 {
        Some("mips")
    } else if read32(&raw, 32) != 0 {
        Some("format")
    } else if read32(&raw, 36) != 1 || read32(&raw, 40) != 0 {
        Some("sample")
    } else if read32(&raw, 44) != 1 {
        Some("layout")
    } else if flags == 0 && width % 4 != 0 {
        Some("plain-buffer-width")
    } else if flags != 0 && (flags & !0x20007 != 0 || flags & 4 == 0) {
        // PHOENIX_V70_PLACED_BUFFER_FLAGS: plain UAV (0x4) observed beside
        // the previously admitted 0x20004 shape.
        Some("flags")
    } else if raw[56..].iter().any(|&b| b != 0) {
        Some("extension-tail")
    } else {
        None
    };
    if let Some(reason) = rejection {
        eprintln!(
            "[phoenix-cxxix] placed rejected reason={reason} hr=DXGI_ERROR_UNSUPPORTED(0x887a0004) dim={} fmt={} layout_word={:#x} initial_layout={:#x} out=null",
            read32(&raw, 0),
            read32(&raw, 32),
            read32(&raw, 44),
            a.r9
        );
        return Ok(UNSUPPORTED);
    }
    // Preserve the descriptor's meaningful fields but canonicalize public ABI
    // padding so GetDesc does not expose uninitialized caller stack bytes.
    raw[4..8].fill(0);
    raw[52..56].fill(0);
    if span > CXXVIII_MAX_PLACED as u64 {
        return Ok(OUT_OF_MEMORY);
    }
    let bytes = span as usize;
    if let Some((_, align)) = texture
        && (a.rdx % align != 0 || !m.can_write(a.rdx, bytes))
    {
        return Ok(INVALID);
    }
    // PHOENIX_V70_PLACED_BUFFER_SPARSE: wave49 demand-backed heaps are
    // sparse-backed rather than physical spans (rerun #37 diagnostic);
    // accept the same backing classes as the texture placement branches.
    if !m.cxxviii_is_physical_span(a.rdx, span) && m.clxxvii_sparse_backing(a.rdx, span).is_none()
    {
        eprintln!(
            "[sparse-contract] placement-backing-reject base={:#x} bytes={span:#x} physical={} sparse_backing={}",
            a.rdx,
            m.cxxviii_is_physical_span(a.rdx, span),
            m.clxxvii_sparse_backing(a.rdx, span).is_some()
        );
        return Ok(INVALID);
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
    // Count every placed resource, including metadata-only textures. Defer
    // the first range failure until the budget check has taken precedence.
    let mut total = 0usize;
    let mut stop = a.rdx.checked_add(span);
    let mut alias = None;
    for r in o.0.values()
        .filter(|x| x.cxxviii_placed_desc.is_some())
        .filter_map(|x| x.resource.as_ref())
    {
        total = total.saturating_add(r.bytes);
        let (Some(end), Some(p), None) = (stop, r.upload, alias) else {
            continue;
        };
        match p.checked_add(r.bytes as u64) {
            None => stop = None,
            Some(existing_end) if a.rdx < existing_end && p < end => alias = Some((p, r.bytes)),
            Some(_) => {}
        }
    }
    if total.saturating_add(bytes) > CXXVIII_MAX_PLACED_TOTAL {
        eprintln!(
            "[phoenix-cxxix] placed rejected reason=total-budget total={total} bytes={bytes} base={:#x}",
            a.rdx
        );
        return Ok(OUT_OF_MEMORY);
    }
    stop.ok_or(FAULT)?;
    if let Some((p, existing_bytes)) = alias {
        eprintln!(
            "[sparse-contract] placed-buffer-alias-reject base={:#x} bytes={width:#x} existing_upload={p:#x} existing_bytes={existing_bytes:#x}",
            a.rdx
        );
        return Ok(INVALID);
    }
    let vt = o.2.clone();
    if vt.len() < 12 {
        return Err(FAULT);
    }
    let dimension = if linear_1d && texture.is_some() {
        ResourceDimension::Texture1D
    } else if volume.is_some() {
        ResourceDimension::Texture3D
    } else {
        ResourceDimension::Buffer
    };
    let desc = ResourceDesc {
        dimension,
        width,
        height: read32(&raw, 24),
        depth_or_array_size: read16(&raw, 28),
        mip_levels: 1,
        format_rgba8: false,
    };
    let mut g = state.graphics.lock().unwrap();
    let h = if texture.is_some() {
        match g.place_typed_texture_metadata(dev, desc, a.rdx, span, read32(&raw, 32)) {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("[placed-volume] rejected base={:#x} bytes={span} error={error:?}", a.rdx);
                return Ok(INVALID);
            }
        }
    } else if let Ok(handle) = g.create_committed_resource(dev, desc, ResourceStates::COMMON, Some(a.rdx)) {
        handle
    } else {
        eprintln!(
            "[phoenix-cxxix] placed rejected reason=create-committed base={:#x} width={width}",
            a.rdx
        );
        return Ok(OUT_OF_MEMORY);
    };
    match allocate(m, &mut o, Kind::Resource, h, Some(a.rcx), &vt) {
        Ok(Some(ptr)) => {
            let obj = o.0.get_mut(&ptr).ok_or(FAULT)?;
            obj.cxxviii_placed_desc = Some(raw);
            obj.resource = Some(ResourceInfo {
                bytes,
                upload: texture.is_none().then_some(a.rdx),
                dimension,
                width,
                height: read32(&raw, 24),
                mip_levels: 1,
                format: read32(&raw, 32),
                initial_state: if texture.is_some() { ResourceStates::UNORDERED_ACCESS.0 } else { 0 },
                flags,
                device_ptr: a.rcx,
                maps: 0,
            });
            if let Err(error) = m.write_u64(out, ptr) {
                g.destroy_resource(h).map_err(|_| FAULT)?;
                o.0.remove(&ptr);
                o.0.get_mut(&a.rcx).ok_or(FAULT)?.references -= 1;
                m.release_heap_allocation(PROCESS_HEAP, ptr);
                return Err(ExitReason::MemoryFault(error));
            }
            if texture.is_some() {
                eprintln!("[placed-texture] object={ptr:#x} base={:#x} bytes={bytes} format={} metadata only", a.rdx, read32(&raw, 32));
                return Ok(0);
            }
            eprintln!(
                "[phoenix-cxxviii] placed buffer object={ptr:#x} base={:#x} bytes={bytes} flags={flags:#x} layout=undefined backing=borrowed-guest",
                a.rdx
            );
            Ok(0)
        }
        result => {
            g.destroy_resource(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

/// Report the real allocation and optimized clear requirements without reducing
/// a multisample texture to a one-sample buffer or changing the guest result.
fn phoenix_v13_msaa_placed_preflight(
    raw: &[u8; 64],
    clear: u64,
    base: u64,
    layout: u64,
    m: &GuestMemory,
) -> Result<(u64, u64, u32, u32, bool), &'static str> {
    if read32(raw, 0) != 3 || !matches!(read32(raw, 36), 2 | 4 | 8) {
        return Err("not MSAA texture2D");
    }
    let desc: &[u8; 56] = raw[..56].try_into().map_err(|_| "descriptor length")?;
    let (size, alignment) = phoenix_v11_shape(desc).ok_or("allocation shape unsupported")?;
    if base % alignment != 0 {
        return Err("MSAA placement alignment");
    }
    if base.checked_add(size).is_none() {
        return Err("placement overflow");
    }
    let mut value = [0u8; 20];
    if clear != 0 {
        m.read_bytes(clear, &mut value)
            .map_err(|_| "unreadable optimized clear")?;
    }
    let fmt = read32(raw, 32);
    let flags = read32(raw, 48);
    let clear_fmt = read32(&value, 0);
    if clear != 0 {
        // DXGI 19 is R32G8X24_TYPELESS, 20 is D32_FLOAT_S8X24_UINT.
        let compatible =
            clear_fmt == fmt || (fmt == 19 && clear_fmt == 20) || (fmt == 27 && clear_fmt == 28);
        if !compatible {
            return Err("incompatible optimized clear format");
        }
        if flags & 2 != 0 && clear_fmt == 20 {
            let depth = f32::from_bits(read32(&value, 4));
            if !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
                return Err("invalid depth clear");
            }
        }
        if flags & 3 == 0 {
            return Err("clear without RT/DS flag");
        }
    }
    if layout > u32::MAX as u64 {
        return Err("layout overflow");
    }
    Ok((
        size,
        alignment,
        fmt,
        clear_fmt,
        m.cxxviii_is_physical_span(base, size),
    ))
}

