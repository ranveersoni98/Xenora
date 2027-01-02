/// Name a shader container by its public magic where one is known.

// CXCVIII: bounded DirectX container directory parser.
// Format reference: LLVM DirectX/DXContainer documentation.
// Structural validation only; not cryptographic validation.

fn cxcviii_dxcontainer_parts(bytes: &[u8]) -> Option<Vec<([u8; 4], usize, usize)>> {
    fn word(bytes: &[u8], at: usize) -> Option<usize> {
        let end = at.checked_add(4)?;
        let raw: [u8; 4] = bytes.get(at..end)?.try_into().ok()?;
        Some(u32::from_le_bytes(raw) as usize)
    }

    if bytes.len() < 32 || bytes.len() > 1024 * 1024 || !bytes.starts_with(b"DXBC") {
        return None;
    }

    let total = word(bytes, 24)?;
    let count = word(bytes, 28)?;

    if total != bytes.len() || count == 0 || count > 128 {
        return None;
    }

    let directory_end = 32usize.checked_add(count.checked_mul(4)?)?;

    if directory_end > total {
        return None;
    }

    let mut parts = Vec::with_capacity(count);
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);

    for i in 0..count {
        let offset = word(bytes, 32 + i * 4)?;

        if offset < directory_end {
            return None;
        }

        let payload = offset.checked_add(8)?;
        let tag: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;

        let size = word(bytes, offset + 4)?;
        let end = payload.checked_add(size)?;

        if end > total || spans.iter().any(|&(a, b)| offset < b && a < end) {
            return None;
        }

        spans.push((offset, end));
        parts.push((tag, payload, size));
    }

    Some(parts)
}

#[cfg(test)]
mod phoenix_cxcviii_tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let mut b = vec![0u8; 48];
        b[..4].copy_from_slice(b"DXBC");
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[24..28].copy_from_slice(&48u32.to_le_bytes());
        b[28..32].copy_from_slice(&1u32.to_le_bytes());
        b[32..36].copy_from_slice(&36u32.to_le_bytes());
        b[36..40].copy_from_slice(b"SHDR");
        b[40..44].copy_from_slice(&4u32.to_le_bytes());
        b
    }

    #[test]
    fn shader_archive_handles_short_reads_boundaries_and_duplicates() {
        let mut bytes = vec![0; SHADER_WINDOW - 2];
        bytes.extend(fixture());
        bytes.resize(SHADER_WINDOW * 2, 0);
        bytes.extend(fixture());
        let mut invalid = fixture();
        invalid[32..36].fill(0);
        bytes.extend(invalid);
        bytes.extend(&fixture()[..40]);
        let mut calls = 0;
        struct ShortReads<'a>(&'a [u8]);
        impl std::io::Read for ShortReads<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                assert!(out.len() <= SHADER_WINDOW);
                let n = out.len().min(117);
                std::io::Read::read(&mut self.0, &mut out[..n])
            }
        }
        let reader = ShortReads(&bytes);
        let found = discover_shader_containers(reader, |blob| {
            assert_eq!(blob, fixture());
            calls += 1;
            true
        }).unwrap();
        assert_eq!(calls, 1);
        assert_eq!(found.values().copied().collect::<Vec<_>>(), [(SHADER_WINDOW - 2) as u64]);
    }

    #[test]
    fn shader_archive_merge_keeps_minimum_in_either_order() {
        let mut a = ShaderLocations::from([([1;32], 90)]);
        let mut b = ShaderLocations::from([([1;32], 12), ([2;32], 11)]);
        merge_shader_locations(&mut a, b.clone());
        merge_shader_locations(&mut b, ShaderLocations::from([([1;32], 90)]));
        assert_eq!(a, b);
        assert_eq!(a[&[1;32]], 12);
    }

    #[test]
    fn phoenix_cxcviii_valid_directory() {
        assert_eq!(
            cxcviii_dxcontainer_parts(&fixture()),
            Some(vec![(*b"SHDR", 44, 4)])
        );
    }

    #[test]
    fn phoenix_cxcviii_truncated_payload() {
        let mut b = fixture();
        b[40..44].copy_from_slice(&100u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }

    #[test]
    fn phoenix_cxcviii_invalid_directory() {
        let mut b = fixture();
        b[32..36].copy_from_slice(&16u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }

    #[test]
    fn phoenix_cxcviii_overlapping_parts() {
        let mut b = fixture();
        b.resize(64, 0);
        b[24..28].copy_from_slice(&64u32.to_le_bytes());
        b[28..32].copy_from_slice(&2u32.to_le_bytes());
        b[32..36].copy_from_slice(&40u32.to_le_bytes());
        b[36..40].copy_from_slice(&40u32.to_le_bytes());
        b[40..44].copy_from_slice(b"SHDR");
        b[44..48].copy_from_slice(&4u32.to_le_bytes());
        assert!(cxcviii_dxcontainer_parts(&b).is_none());
    }
}

// CXCIX: public DXIL program envelope.
// Validates bounds and stage, not LLVM instruction semantics.

#[derive(Debug, PartialEq, Eq)]
struct CxcixDxilProgram {
    shader_kind: u16,
    shader_model: u8,
    dxil_version: u32,
    bitcode_offset: usize,
    bitcode_size: usize,
}

fn cxcix_parse_dxil_program(bytes: &[u8]) -> Option<CxcixDxilProgram> {
    fn word(b: &[u8], at: usize) -> Option<u32> {
        let raw: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;

        Some(u32::from_le_bytes(raw))
    }

    if bytes.len() < 24 || bytes.len() > 1048576 {
        return None;
    }

    let version = word(bytes, 0)?;
    let program_size = (word(bytes, 4)? as usize).checked_mul(4)?;

    if program_size != bytes.len() || bytes.get(8..12)? != b"DXIL" {
        return None;
    }

    let dxil_version = word(bytes, 12)?;

    // Bitcode offset is relative to the BitcodeHeader at +8.
    let relative_offset = word(bytes, 16)? as usize;
    let bitcode_size = word(bytes, 20)? as usize;

    if relative_offset < 16 || bitcode_size < 4 {
        return None;
    }

    let start = 8usize.checked_add(relative_offset)?;
    let end = start.checked_add(bitcode_size)?;

    let bitcode = bytes.get(start..end)?;

    if !bitcode.starts_with(b"BC\xc0\xde") {
        return None;
    }

    Some(CxcixDxilProgram {
        shader_kind: (version >> 16) as u16,
        shader_model: (version & 0xff) as u8,
        dxil_version,
        bitcode_offset: start,
        bitcode_size,
    })
}

#[cfg(test)]
mod phoenix_cxcix_tests {
    use super::*;

    // Authored program envelope, not an executable shader.
    fn fixture() -> Vec<u8> {
        let mut b = vec![0u8; 32];

        for (at, value) in [(0, 0x00010060u32), (4, 8), (12, 0x100), (16, 16), (20, 8)] {
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }

        b[8..12].copy_from_slice(b"DXIL");
        b[24..28].copy_from_slice(b"BC\xc0\xde");

        b
    }

    #[test]
    fn phoenix_cxcix_valid_envelope() {
        let p = cxcix_parse_dxil_program(&fixture()).unwrap();

        assert_eq!(p.shader_kind, 1);
        assert_eq!(p.shader_model, 0x60);
        assert_eq!(p.bitcode_offset, 24);
        assert_eq!(p.bitcode_size, 8);
    }

    #[test]
    fn phoenix_cxcix_invalid_offset() {
        let mut b = fixture();
        b[16..20].copy_from_slice(&0u32.to_le_bytes());

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_invalid_size() {
        let mut b = fixture();
        b[20..24].copy_from_slice(&100u32.to_le_bytes());

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_invalid_bitcode_magic() {
        let mut b = fixture();
        b[24] = 0;

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }

    #[test]
    fn phoenix_cxcix_truncated_program() {
        let mut b = fixture();
        b.truncate(28);

        assert!(cxcix_parse_dxil_program(&b).is_none());
    }
}

fn shader_container_kind(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"XR2S") {
        "XR2S"
    } else if bytes.starts_with(b"DXBC") {
        "DXBC"
    } else if bytes.starts_with(b"DXIL") {
        "DXIL"
    } else {
        "unknown"
    }
}

/// FNV-1a fingerprint of a shader blob. It identifies a pipeline cache entry
/// by content within diagnostics; it is not a signature or security boundary.
fn shader_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn new_dxil_pipeline(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r9 != 0 {
        m.check_write(a.r9, 8).map_err(ExitReason::MemoryFault)?;
        m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
    }
    if !matches!(read_iid(m, a.r8)?, Some(v) if is_pipeline_iid(&v)) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx == 0 {
        return Ok(INVALID);
    }
    // Public D3D12_GRAPHICS_PIPELINE_STATE_DESC, Win64 ABI (656 bytes).
    let mut raw = [0u8; 656];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let mut shaders = Vec::new();
    for offset in [8usize, 24] {
        let ptr = read64(&raw, offset);
        let n = read64(&raw, offset + 8);
        if ptr == 0 || !(20..=1024 * 1024).contains(&n) {
            return Ok(INVALID);
        }
        let mut bytes = vec![0u8; n as usize];
        m.read_bytes(ptr, &mut bytes)
            .map_err(ExitReason::MemoryFault)?;
        shaders.push(bytes);
    }
    let shader_trace = std::env::var_os("XENORA_CXXXIX_SHADER_TRACE").is_some();
    if shader_trace {
        eprintln!(
            "[CXXXIX] CreateGraphicsPipelineState vs={} ({} bytes, {:016x}) ps={} ({} bytes, {:016x}) identical={}",
            shader_container_kind(&shaders[0]),
            shaders[0].len(),
            shader_fingerprint(&shaders[0]),
            shader_container_kind(&shaders[1]),
            shaders[1].len(),
            shader_fingerprint(&shaders[1]),
            shaders[0] == shaders[1]
        );
    }
    let is_xr2s = shaders[0].starts_with(b"XR2S") && shaders[1].starts_with(b"XR2S");
    if is_xr2s {
        let input_ptr = read64(&raw, 552);
        let input_count = read32(&raw, 560);
        if input_count > 4 || (input_count > 0 && input_ptr == 0) {
            if shader_trace {
                eprintln!(
                    "[CXXXIX] XR2S input layout rejected: count={input_count} ptr={input_ptr:#x}"
                );
            }
            return Ok(UNSUPPORTED);
        }
        if input_count > 0 {
            let mut elem = vec![0u8; input_count as usize * 32];
            m.read_bytes(input_ptr, &mut elem)
                .map_err(ExitReason::MemoryFault)?;
        }
        if read32(&raw, 572) != 3
            || read32(&raw, 576) != 1
            || !matches!(read32(&raw, 580), 28 | 87)
            || read32(&raw, 616) != 1
        {
            if shader_trace {
                eprintln!(
                    "[CXXXIX] XR2S pipeline state rejected: prim={} rtv={} format={} samples={}",
                    read32(&raw, 572),
                    read32(&raw, 576),
                    read32(&raw, 580),
                    read32(&raw, 616)
                );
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
        if !o.0.get(&read64(&raw, 0)).is_some_and(|x| {
            matches!(x.kind, Kind::EmptyRoot | Kind::RootSignature) && x.parent == Some(a.rcx)
        }) {
            return Ok(INVALID);
        }
        let pso_handle = {
            let mut g = state.graphics.lock().unwrap();
            match g.create_rdna2_pipeline(dev_handle, &shaders[0], &shaders[1]) {
                Ok(h) => h,
                Err(error) => {
                    if shader_trace {
                        eprintln!("[CXXXIX] XR2S pipeline translation rejected: {error:?}");
                    }
                    return Ok(UNSUPPORTED);
                }
            }
        };
        if a.r9 == 0 {
            let _ = state
                .graphics
                .lock()
                .unwrap()
                .destroy_rdna2_pipeline(pso_handle);
            return Ok(1);
        }
        match allocate(m, &mut o, Kind::Rdna2Pipeline, pso_handle, Some(a.rcx), vt) {
            Ok(Some(ptr)) => {
                m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
                return Ok(0);
            }
            result => {
                let _ = state
                    .graphics
                    .lock()
                    .unwrap()
                    .destroy_rdna2_pipeline(pso_handle);
                return match result {
                    Err(e) => Err(e),
                    _ => Ok(OUT_OF_MEMORY),
                };
            }
        }
    }
    if shaders.iter().any(|s| s.len() < 32) {
        if shader_trace {
            eprintln!("[CXXXIX] shader container shorter than 32 bytes");
        }
        return Ok(INVALID);
    }
    // Resource-free VS/PS, no stream output, no vertex inputs, one RGBA8
    // target, no blending/depth/stencil, solid no-cull, sample count one.
    if [40, 48, 56, 64, 72, 80, 88, 104, 552, 632, 640]
        .into_iter()
        .any(|i| read64(&raw, i) != 0)
        || [
            96, 112, 116, 120, 124, 128, 132, 464, 468, 472, 480, 484, 488, 492, 496, 508, 560,
            568, 612, 620, 648,
        ]
        .into_iter()
        .any(|i| read32(&raw, i) != 0)
        || read32(&raw, 448) != u32::MAX
        || read32(&raw, 452) != 3
        || read32(&raw, 456) != 1
        || read32(&raw, 460) > 1
        || read32(&raw, 476) != 1
        || raw[164] != 15
        || read32(&raw, 572) != 3
        || read32(&raw, 576) != 1
        || read32(&raw, 580) != 28
        || read32(&raw, 616) != 1
        || read32(&raw, 624) > 1
        || (584..612).step_by(4).any(|i| read32(&raw, i) != 0)
    {
        if shader_trace {
            eprintln!(
                "[CXXXIX] DXIL pipeline rejected: root={:#x} node_mask={:#x} prim={} rtv={} format={} samples={} dsv={}",
                read64(&raw, 0),
                read64(&raw, 552),
                read32(&raw, 572),
                read32(&raw, 576),
                read32(&raw, 580),
                read32(&raw, 616),
                read32(&raw, 624)
            );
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
    if !o
        .0
        .get(&read64(&raw, 0))
        .is_some_and(|x| x.kind == Kind::EmptyRoot && x.parent == Some(a.rcx))
    {
        return Ok(INVALID);
    }
    let Some(id) = state
        .graphics
        .lock()
        .unwrap()
        .provisioned_dxil_id(&shaders[0], &shaders[1])
    else {
        if shader_trace {
            eprintln!(
                "[CXXXIX] no provisioned DXIL renderer for vs={} ps={}",
                shader_container_kind(&shaders[0]),
                shader_container_kind(&shaders[1])
            );
        }
        return Ok(UNSUPPORTED);
    };
    if a.r9 == 0 {
        return Ok(1);
    }
    let Some(ptr) = allocate(
        m,
        &mut o,
        Kind::DxilPipeline,
        GraphicsHandle::NULL,
        Some(a.rcx),
        vt,
    )?
    else {
        return Ok(OUT_OF_MEMORY);
    };
    o.0.get_mut(&ptr).unwrap().dxil_pipeline = Some(id);
    m.write_u64(a.r9, ptr).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
/// Per-draw/per-list drop tracing is opt-in via existing
/// `XENORA_SLOT86_TRACE` flag, parsed once (cached) so hot paths pay one
/// atomic load instead of an environment lookup per call. Counters always
/// advance; a detailed line is emitted only for the first occurrence and
/// every 1024th occurrence while tracing is on, so a traced run cannot
/// flood the log with one line per dropped draw or suppressed bind.
fn dxil_drop_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_SLOT86_TRACE").is_some())
}

/// Count one dropped draw/bind/suppress event; emit the formatted `line`
/// for the first occurrence and every 1024th, but only when tracing is on.
fn dxil_drop_trace(counter: &std::sync::atomic::AtomicUsize, line: impl FnOnce(usize) -> String) {
    use std::sync::atomic::Ordering;
    let total = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if dxil_drop_trace_enabled() && (total == 1 || total % 1024 == 0) {
        eprintln!("{}", line(total));
    }
}

static DXIL_DEFERRED_BIND_DROPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_MRT_SUPPRESSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static DXIL_MRT_BIND_ERRORS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_DRAW_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Screen-class draw accounting (`[PHOENIX-SCREEN-DRAW]`): a
/// fullscreen/screen-class pipeline (see `slot86_retry_is_screen` in
/// `pso.rs`) whose first bind finds its compile still pending must
/// not lose a one-time screen pass silently -- that pass may never
/// be drawn again this session. `WAITS` counts binds that kept
/// waiting inside the screen long wait instead of dropping at the
/// first pending outcome; `PENDING_DROPS` counts binds still
/// unpromoted when that long wait expired (the pipeline is then
/// re-queued for its next bind by
/// `slot86_requeue_screen_after_pending_drop` in `pso.rs`, loudly,
/// never silently); `DRAWS_DROPPED` counts draws dropped for such a
/// pending screen bind -- on a whole-list-suppressed list or, for a
/// pending-expiry bind, on the per-draw pending path
/// (`DXIL_PENDING_DROP_BY_LIST` below) -- recognized through
/// `DXIL_PENDING_SCREEN_BY_LIST` below.
/// Counters always advance; log lines are sampled (first occurrence
/// and every 1024th per counter) and unconditional, unlike the
/// trace-gated drop lines above, so a screen pending-drop is
/// visible in an ordinary run log.
static DXIL_SCREEN_DRAW_WAITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_SCREEN_DRAW_PENDING_DROPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_SCREEN_DRAWS_DROPPED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Advance one screen-draw counter and emit its sampled
/// `[PHOENIX-SCREEN-DRAW]` line (first occurrence, then every
/// 1024th) with all three counters for context.
fn dxil_screen_draw_count(
    counter: &std::sync::atomic::AtomicUsize,
    event: &str,
    list: u64,
    pipeline: u64,
    detail: &str,
) {
    use std::sync::atomic::Ordering;
    let total = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total % 1024 == 0 {
        eprintln!(
            "[PHOENIX-SCREEN-DRAW] event={event} list={list:#x} pipeline={pipeline:#x} detail={detail} waits={} pending_drops={} draws_dropped={} total={total}",
            DXIL_SCREEN_DRAW_WAITS.load(Ordering::Relaxed),
            DXIL_SCREEN_DRAW_PENDING_DROPS.load(Ordering::Relaxed),
            DXIL_SCREEN_DRAWS_DROPPED.load(Ordering::Relaxed),
        );
    }
}

/// Diagnostic-only record of a list whose current suppressed state
/// came from a screen-class bind that exhausted its long wait still
/// pending-compile: list guest pointer -> pipeline guest pointer.
/// Lets the suppressed-draw branch in `ListDxilDraw` attribute that
/// draw drop to the screen class instead of the generic suppressed
/// count. Bounded like the rectangle-topology map (cleared at 512
/// lists) and cleared whenever the list binds any pipeline
/// successfully, so it never routes a draw.
static DXIL_PENDING_SCREEN_BY_LIST: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

fn dxil_note_pending_screen(list: u64, pipeline: u64) {
    let mut map = DXIL_PENDING_SCREEN_BY_LIST.lock().unwrap();
    if map.len() >= 512 && !map.contains_key(&list) {
        map.clear();
    }
    map.insert(list, pipeline);
}

fn dxil_clear_pending_screen(list: u64) {
    DXIL_PENDING_SCREEN_BY_LIST.lock().unwrap().remove(&list);
}

fn dxil_pending_screen(list: u64) -> Option<u64> {
    DXIL_PENDING_SCREEN_BY_LIST
        .lock()
        .unwrap()
        .get(&list)
        .copied()
}

/// Whether a deferred pipeline's retry snapshot classes it screen.
/// Snapshot-less entries (permanently refused shapes) are not
/// screen, matching the classification lookup in
/// `dxil_retry_deferred_waiting`.
fn dxil_pipeline_is_screen(objects: &Mutex<Objects>, pipeline: u64) -> bool {
    let key = slot86_deferred_retry_key(objects, pipeline);
    SLOT86_DEFERRED_RETRIES
        .lock()
        .map(|retries| {
            retries
                .get(&key)
                .and_then(|entry| entry.snapshot.as_ref())
                .is_some_and(|snapshot| snapshot.screen)
        })
        .unwrap_or(false)
}

/// Whether a compile is in flight for this pipeline right now (its
/// retry entry's claim is held by a prewarm worker or a bind-time
/// retry), snapshot at the bind-drop decision. Same lock discipline
/// as `dxil_pipeline_is_screen`: brief registry lock, no Objects
/// lock held by the caller.
fn dxil_pipeline_compile_in_flight(objects: &Mutex<Objects>, pipeline: u64) -> bool {
    let key = slot86_deferred_retry_key(objects, pipeline);
    SLOT86_DEFERRED_RETRIES
        .lock()
        .map(|retries| retries.get(&key).is_some_and(|entry| entry.in_flight))
        .unwrap_or(false)
}

/// Per-draw pending-drop accounting (`DXIL_PENDING_DRAW_DROPS`):
/// draws dropped because this list bound a pipeline whose compile
/// was still pending when its bind wait expired. Counted on every
/// such draw (the counter always advances); the log line is the
/// trace-gated sampled `[PHOENIX-LIST-DRAW-DROP]` line, exactly as
/// for whole-list suppressed draws. Screen-class pending draws are
/// additionally counted loudly in `DXIL_SCREEN_DRAWS_DROPPED` by the
/// draw path (see `DXIL_PENDING_SCREEN_BY_LIST` above).
static DXIL_PENDING_DRAW_DROPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// List -> pipeline whose bind expired still pending-compile (see
/// `dxil_bind_drop_is_per_draw_pending`). Unlike the diagnostic-only
/// pending-screen map, this record routes draws: `ListDxilDraw`
/// (below, same file) drops a draw while its list's record names a
/// pipeline that is still a deferred `DxilPipeline` on the list's
/// device, instead of recording it against whatever pipeline state
/// preceded the failed bind. It never sets `list.dxil_suppressed`,
/// so draws bound to other (compiled) pipelines on the same list
/// after a successful rebind record normally -- every successful
/// bind clears the record, and a stale record (pipeline promoted,
/// released, or reused) is filtered out and cleared at the draw.
/// Bounded like the pending-screen map (cleared at 512 lists).
///
/// Follow-up outside this file (not edited here, by scope):
/// `ListDrawIndexed` in `list_batch.rs` (its
/// `list.dxil_suppressed || list.multi_target` check) must also
/// drop while `dxil_pending_drop(list)` names a still-deferred
/// pipeline, or indexed draws for a pending pipeline would record
/// against stale state until that check lands. Until then the
/// whole-list flag remains set for every non-pending refusal, and
/// only the pending-expiry path is per-draw.
static DXIL_PENDING_DROP_BY_LIST: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

fn dxil_note_pending_drop(list: u64, pipeline: u64) {
    let mut map = DXIL_PENDING_DROP_BY_LIST.lock().unwrap();
    if map.len() >= 512 && !map.contains_key(&list) {
        map.clear();
    }
    map.insert(list, pipeline);
}

fn dxil_clear_pending_drop(list: u64) {
    DXIL_PENDING_DROP_BY_LIST.lock().unwrap().remove(&list);
}

fn dxil_pending_drop(list: u64) -> Option<u64> {
    DXIL_PENDING_DROP_BY_LIST
        .lock()
        .unwrap()
        .get(&list)
        .copied()
}

/// Whether a non-promoted bind outcome is a pending-compile expiry
/// whose drop scope is only draws for that pipeline (per-draw, via
/// `DXIL_PENDING_DROP_BY_LIST`), rather than a terminal-for-this-
/// attempt refusal that suppresses the whole list
/// (`list.dxil_suppressed`, as before). Pure over the outcome plus
/// the snapshot signals at the drop decision (`in_flight`: a compile
/// claim is held right now; `screen`: the snapshot classifies the
/// pipeline screen) so the table is unit-tested without compiles.
///
/// - `BudgetExhausted`: pending retry admission at the deadline
///   (or the same-present skip) -- per-draw for every class.
/// - `RefusedRecent` with a compile in flight: the wait expired
///   still pending-compile -- per-draw. With nothing in flight it
///   is the timestamp guard after a failed compile, which spent no
///   wait on a live compile -- whole-list, as before. Screen binds
///   reach `RefusedRecent` as a return only at their long-wait
///   deadline (the guard is waited out, see
///   `dxil_retry_should_wait`), so for screen it is always a
///   pending expiry -- per-draw.
/// - `Failed` for the screen class likewise returns only at the
///   long-wait deadline (re-queued there) -- per-draw. An ordinary
///   failed compile is terminal for this attempt -- whole-list.
/// - `RefusedPermanent` is never pending -- whole-list, even if a
///   compile claim somehow still reads in flight.
///
/// The `in_flight` snapshot is taken at the drop decision, after
/// the wait loop returns: a compile that lands (prewarms) in the
/// gap reads as not-in-flight and falls back to the conservative
/// whole-list suppression for `RefusedRecent`, never to recording
/// against stale pipeline state. The next bind promotes it.
fn dxil_bind_drop_is_per_draw_pending(
    outcome: &Slot86RetryOutcome,
    in_flight: bool,
    screen: bool,
) -> bool {
    match outcome {
        Slot86RetryOutcome::BudgetExhausted => true,
        Slot86RetryOutcome::RefusedRecent => in_flight || screen,
        Slot86RetryOutcome::Failed(_) => screen,
        Slot86RetryOutcome::RefusedPermanent(_) | Slot86RetryOutcome::Promoted(_) => false,
    }
}
/// Restricting `OMSetDepthBounds` calls recorded by
/// `dxil_depth_bounds_method` below. The bounds are recorded on the list
/// and carried to every draw, but no current renderer applies them (Metal
/// has no depth-bounds test in `MTLRenderPipelineDescriptor`; the encoder
/// route is macOS 26+ in the Metal crate, and the shader-discard route
/// needs a translator that already carries fragment depth), so each
/// restricting call is counted here instead of being silently dropped.
static DXIL_DEPTH_BOUNDS_UNAPPLIED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Rectangle-list accounting for the DXIL list paths: console list
/// topology 17 (`RECTANGLES` in larp's `draw.rs`) draws and their fate at
/// `ListDxilDraw` (below) and `ListDrawIndexed` (`list_batch.rs`).
///
/// The recorded list topology (`SetPrimitiveTopology`, applied to
/// exec state) keys the V44 strip expansion in
/// `phoenix_v44_parts/impl_v44.rs`, while rectangle completion there
/// keys on the *pipeline* topology (type 19) -- the two values are
/// separate fields (see `pipeline_stream::PrimitiveTopology`). These
/// counters therefore only classify each draw by the most recent
/// `ListDxilTopology` call on the same list object, mirroring larp's
/// list-state topology: attempted = a draw arrived while the list's last
/// topology was 17, recorded = it passed the suppression checks and was
/// recorded (the provisioned-DXIL branch records one triangle), dropped =
/// it was suppressed (deferred pipeline or multi-target). The map is
/// diagnostic-only, bounded, and never routes a draw.
static DXIL_RECT_TOPOLOGY_SETS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_RECT_DRAWS_ATTEMPTED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_RECT_DRAWS_RECORDED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_RECT_DRAWS_DROPPED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_LIST_RECT_TOPOLOGY: Mutex<BTreeMap<u64, bool>> = Mutex::new(BTreeMap::new());

/// Triangle-strip bookkeeping for the DXIL list paths. Console topology
/// 5 is the triangle strip, a real topology the reference runtime
/// forwards to its D3D12 list (`IASetPrimitiveTopology`), where the
/// hardware expands it. Strip draws are recorded with their raw
/// vertex/index count (topology state travels in the recorded
/// `SetPrimitiveTopology` command) and expanded to a triangle list at
/// draw staging in the V44 path; non-V44 executors reject longer
/// strips loudly instead of drawing the wrong triangles. This map is
/// diagnostic-size bounded like the rectangle map and never routes a
/// draw; it only feeds the throttled `[PHOENIX-LIST-STRIP-DRAW]` count
/// line (with the guest count) so strip shapes stay visible in logs.
static DXIL_STRIP_TOPOLOGY_SETS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_STRIP_DRAWS_RECORDED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_LIST_STRIP_TOPOLOGY: Mutex<BTreeMap<u64, bool>> = Mutex::new(BTreeMap::new());

/// Advance one rectangle counter and emit a `[PHOENIX-RECT]` snapshot of
/// all four counters on its first advance and every 1024th thereafter.
/// Unconditional (unlike `dxil_drop_trace`): the run logs already carry
/// one unconditional line per topology-17 set from
/// `cmd_set_primitive_topology`, and this throttled snapshot is what
/// distinguishes attempted rect draws from recorded and dropped ones.
fn dxil_rect_count(counter: &std::sync::atomic::AtomicUsize, event: &str, list_ptr: u64) {
    use std::sync::atomic::Ordering;
    let total = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total % 1024 == 0 {
        eprintln!(
            "[PHOENIX-RECT] {event} list={list_ptr:#x} topology17_sets={} attempted={} recorded={} dropped={}",
            DXIL_RECT_TOPOLOGY_SETS.load(Ordering::Relaxed),
            DXIL_RECT_DRAWS_ATTEMPTED.load(Ordering::Relaxed),
            DXIL_RECT_DRAWS_RECORDED.load(Ordering::Relaxed),
            DXIL_RECT_DRAWS_DROPPED.load(Ordering::Relaxed),
        );
    }
}

/// Remember the latest accepted topology for one list object, for the
/// rectangle classification above. Bounded: at 512 tracked lists the map
/// is cleared (counters are unaffected; later sets repopulate it).
fn dxil_rect_note_topology(list_ptr: u64, topology: u32) {
    let is_rect = topology == 17;
    let mut map = DXIL_LIST_RECT_TOPOLOGY.lock().unwrap();
    if map.len() >= 512 && !map.contains_key(&list_ptr) {
        map.clear();
    }
    map.insert(list_ptr, is_rect);
    drop(map);
    if is_rect {
        dxil_rect_count(&DXIL_RECT_TOPOLOGY_SETS, "topology17-set", list_ptr);
    }
}

fn dxil_list_is_rect_topology(list_ptr: u64) -> bool {
    DXIL_LIST_RECT_TOPOLOGY
        .lock()
        .unwrap()
        .get(&list_ptr)
        .copied()
        .unwrap_or(false)
}

/// Record whether this list's most recent topology is the triangle strip
/// (console topology 5), so the draw paths can count strip draws.
fn dxil_note_strip_topology(list_ptr: u64, topology: u32) {
    let is_strip = topology == 5;
    let mut map = DXIL_LIST_STRIP_TOPOLOGY.lock().unwrap();
    if map.len() >= 512 && !map.contains_key(&list_ptr) {
        map.clear();
    }
    map.insert(list_ptr, is_strip);
    drop(map);
    if is_strip {
        use std::sync::atomic::Ordering;
        let total = DXIL_STRIP_TOPOLOGY_SETS.fetch_add(1, Ordering::Relaxed) + 1;
        if total == 1 || total % 64 == 0 {
            eprintln!(
                "[PHOENIX-STRIP-TOPO] list={list_ptr:#x} sets={total} note=triangle strip recorded; expansion happens at draw staging"
            );
        }
    }
}

fn dxil_list_is_strip_topology(list_ptr: u64) -> bool {
    DXIL_LIST_STRIP_TOPOLOGY
        .lock()
        .unwrap()
        .get(&list_ptr)
        .copied()
        .unwrap_or(false)
}

/// Count one strip draw being recorded, logging the first and every
/// 256th thereafter. `count` is the guest vertex count (non-indexed)
/// or index count (indexed), so the run log shows the recorded strip
/// shapes; `strip_triangles` is the expansion size (`count - 2`, the
/// length of `crate::graphics::triangle_strip_positions(count)`).
fn dxil_strip_draw_recorded(list_ptr: u64, indexed: bool, count: u32) {
    use std::sync::atomic::Ordering;
    let total = DXIL_STRIP_DRAWS_RECORDED.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total % 256 == 0 {
        eprintln!(
            "[PHOENIX-LIST-STRIP-DRAW] list={list_ptr:#x} indexed={indexed} total={total} count={count} strip_triangles={} reason=triangle-strip-recorded-for-staging-expansion",
            count.saturating_sub(2)
        );
    }
}

/// Re-verify an RTV/DSV slot's source resource at `OMSetRenderTargets`
/// time (larp F16/#4810: staged views outliving their textures caused GPU
/// faults). The slot records the source resource's COM pointer and
/// graphics handle (monotonic id + generation) at view creation; the COM
/// object must still exist, still carry the recorded handle, and still
/// record a resource owned by this device. A null view (ptr 0) is handled
/// by the caller and never reaches this check.
fn rtv_slot_resource_lifetime(
    o: &Objects,
    heap_ptr: u64,
    slot: usize,
    ptr: u64,
    handle: GraphicsHandle,
    device: u64,
) -> Result<(), ExitReason> {
    let live = o.0.get(&ptr).is_some_and(|res| {
        res.handle == handle
            && res
                .resource
                .as_ref()
                .is_some_and(|info| info.device_ptr == device)
    });
    if !live {
        eprintln!(
            "[descriptor-lifetime] stale view heap={heap_ptr:#x} slot={slot} resource={ptr:#x} handle={handle:?}"
        );
        return Err(FAULT);
    }
    Ok(())
}

/// `OMSetDepthBounds(float min, float max)` for the DXIL list path
/// (`ListDxilDepthBounds`): record the bounds as per-list state via
/// `GraphicsContext::cmd_set_depth_bounds`.
///
/// The float arguments arrive in XMM1/XMM2 (Win64 argument positions 1
/// and 2; the integer registers hold stale values on this call), the same
/// source the console `ListDepthBounds` handler reads in
/// `register_objects.rs`. `dxil_method` cannot serve this call: its
/// signature carries `Win64Args` only, with no `CpuState`.
///
/// Restricting bounds are additionally counted in
/// `DXIL_DEPTH_BOUNDS_UNAPPLIED` with a throttled diagnostic, because no
/// current renderer applies the recorded state yet (see the counter's
/// doc); unrestricted `(0.0, 1.0)` bounds record without a diagnostic.
///
/// Registration wiring is pending outside this file: `register_services.rs`
/// must register this handler under `ListDxilDepthBounds` with a closure
/// that passes the `CpuState` it currently discards, and
/// `register_objects.rs` must place its trampoline at the list vtable's
/// `OMSetDepthBounds` slot. The console layout already reaches the same
/// recording path through slot 68/70 without this handler.
#[allow(dead_code)] // pending registration wiring; see doc above
fn dxil_depth_bounds_method(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    cpu: &crate::cpu::CpuState,
) -> Result<u64, ExitReason> {
    let min_depth = f32::from_bits(cpu.xmm[1] as u32);
    let max_depth = f32::from_bits(cpu.xmm[2] as u32);
    let mut o = objects.lock().unwrap();
    let list_handle =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?
            .handle;
    state
        .graphics
        .lock()
        .unwrap()
        .cmd_set_depth_bounds(list_handle, min_depth, max_depth)
        .map_err(|_| FAULT)?;
    if crate::graphics::depth_bounds_restricts(min_depth, max_depth) {
        dxil_drop_trace(&DXIL_DEPTH_BOUNDS_UNAPPLIED, |total| {
            format!(
                "[depth-bounds-unapplied] list={:#x} min={min_depth} max={max_depth} recorded total={total}: no renderer applies depth bounds yet",
                a.rcx
            )
        });
    }
    Ok(0)
}

/// Bounded bind-wait budget policy for `dxil_retry_deferred_waiting`
/// below. The legacy policy waited up to 10 s for every class, which
/// parks the binding guest thread for the whole compile whenever a
/// background prewarm is still running. The reference budgets this
/// replaces are far tighter (larp: a shared 500 ms-per-frame retry
/// budget with lasting escalation; macbox live budgets of 2-6 ms after
/// frame 300, opt-in), but Xenora deliberately keeps a conservative
/// middle ground so a merely-slow compile still lands on this bind in
/// the common case:
///
/// - Lasting pipelines (compute/bake, classified in the pso retry
///   snapshot; see `slot86_retry_is_lasting` in `pso.rs`) keep the
///   legacy long wait at every stage.
/// - Screen/fullscreen pipelines (classified in the pso retry
///   snapshot; see `slot86_retry_is_screen` in `pso.rs`: vertex
///   shader, no vertex input layout, no depth, not mesh) likewise
///   keep the long wait at every stage and are never
///   burst-tightened. They sit on the present path, so the render
///   thread waits to a present deadline for them rather than
///   dropping the frame's screen pass after a 10/25 ms burst
///   budget; their prewarm also runs ahead of the priority lane on
///   a dedicated normal-QoS worker in `pso.rs`. Within that long
///   wait a screen bind also waits out the two pending outcomes an
///   ordinary bind drops on sight -- the timestamp guard after a
///   failed prewarm with nothing in flight, and a failed inline
///   compile (each retry is spaced by that same guard in `pso.rs`,
///   so attempts stay bounded) -- because a one-time screen pass
///   drawn while its pipeline is pending would otherwise be
///   dropped and stay missing for the session. See
///   `dxil_retry_should_wait`. If the long wait still expires, the
///   bind drops for that recording but the pipeline is re-queued
///   for its next bind and the drop is counted loudly
///   (`[PHOENIX-SCREEN-DRAW]`); it is never silently dropped. A
///   permanently refused screen-shaped pipeline has no retry
///   snapshot and is not in this class: it drops as before. The
///   long wait is additionally capped by a shared inter-present
///   window (`DXIL_SCREEN_WAIT_WINDOW`, 15 s -- the reference
///   default): the first screen bind after a present establishes
///   the window end and later screen binds before the next present
///   share that same end instead of each refilling a fresh 10 s, so
///   total screen waiting between two presents is bounded rather
///   than multiplied by the number of screen binds in the frame.
///   This matters for the measured guest shape (a ~50,000-pipeline
///   creation run whose screen passes recur at present cadence,
///   several per frame): per-bind refill let each pending screen
///   pipeline park the binding thread for another 10 s in turn.
///   An already-expired window leaves the deadline in the past --
///   the first poll still attempts promotion or an inline compile,
///   and a still-pending outcome then drops loudly and re-queues
///   as above -- and the next present starts a fresh window. The
///   window is keyed on the same present count snapshot as grace
///   below, so a contended read (0) keys the window on 0 until an
///   uncontended snapshot observes a newer present.
/// - Startup grace, frame-aware: the long wait also applies while
///   the bind-wait ordinal is within the first 300 waits entered this
///   process AND the graphics present counter (`milestone_counters`,
///   a process-wide present/pipelines-created/draws snapshot readable
///   from `ServicesState`) is below 300, until the first large frame
///   is observed (below). Passing either legacy bound no longer ends
///   grace by itself when a pipeline-creation burst is still
///   unpresented: an extended grace keeps the long wait while no
///   large frame has been observed, a burst of at least
///   `DXIL_BIND_WAIT_GRACE_BURST_PIPELINES` pipelines has been
///   created since the last observed present (the burst is still
///   being presented/bound), and the absolute caps
///   (`DXIL_BIND_WAIT_GRACE_ABS_BINDS` waits,
///   `DXIL_BIND_WAIT_GRACE_ABS_PRESENTS` presents) have not been
///   passed. The 300-present bound used to be a cliff: hundreds of
///   tiny prologue/loading presents ended grace mid-burst even
///   though no real frame had presented yet. Frame size is judged
///   from the same milestone snapshot observed at bind entry
///   (`DxilBurstGraceTracker` below): a frame is large when the
///   finalized-draws delta since the previous bind observation,
///   averaged over the presents that advanced in between, reaches
///   `DXIL_LARGE_FRAME_DRAWS_PER_PRESENT`. That averaging is a
///   snapshot-cadence approximation (like the scheduler's milestone
///   batch split): binds between presents observe each present
///   closely, while a long bind-free run dilutes one large frame
///   into the average -- the absolute caps still bound that case.
///   Once a large frame is observed, grace (legacy and extended)
///   ends at once: startup is over, compiles should be warm, and
///   ordinary binds tighten even if the legacy counts are low. The
///   absolute caps are the no-infinite-wait bound for a workload
///   that presents only small frames and keeps creating pipelines
///   forever: after them, binds tighten regardless of burst or
///   frame size. If the milestone counters cannot be read without
///   blocking (graphics lock contended by an in-flight compile),
///   presents reads as 0 for the other snapshot uses and the tracker
///   is not advanced on that entry -- its last large-frame/burst
///   verdict is reused, and the bind-count bounds alone govern any
///   change until an uncontended snapshot lands.
/// - After grace, ordinary graphics binds get 25 ms while quiet
///   (at most 8 concurrent bind waiters, snapshot at entry) and 10 ms
///   in a burst (more than 8 concurrent waiters).
/// - Same-present skip for those tightened ordinary binds (larp
///   `budgeted_wait`'s `SkipInFlight`, there opt-in under
///   `LARP_PIPELINE_WAIT_MS`): the first tightened wait that expires
///   still pending-compile records the present count for that
///   pipeline (`DXIL_INFLIGHT_MISSED` below), and a later bind of the
///   same pipeline at the same present (`presents <= recorded`, the
///   `<=` also covering a contended present read falling back to 0,
///   as larp's `frame <= dropped_frame` covers out-of-order frames)
///   still gets its first poll -- promotion of a landed prewarm or
///   the inline claim/fallback in `pso.rs` -- and then returns the
///   pending outcome at once instead of re-polling a fresh 10/25 ms
///   for every repeat bind in the burst. The next present waits
///   normally again. Lasting, screen and grace binds keep the long
///   wait and never skip (screen binds are already bounded jointly
///   by the shared inter-present window above, not per pipeline);
///   a failed inline compile records no miss here, since the
///   timestamp guard in `pso.rs` already spaces its retry.
///
/// Exhausting the budget preserves the outcome contract: the loop
/// returns the same `RefusedRecent`/`BudgetExhausted` outcome it
/// would have returned at the old deadline, and the caller records
/// the deferred drop (counted loudly either way). The drop scope is
/// split by outcome kind (see `dxil_bind_drop_is_per_draw_pending`
/// below): a wait that expired still pending-compile (or still
/// waiting for retry admission) drops only draws for that pipeline
/// on this list (`DXIL_PENDING_DROP_BY_LIST`, consumed by
/// `ListDxilDraw` in this file; the indexed-draw consumer in
/// `list_batch.rs` is the documented follow-up site), leaving the
/// list's other draws recorded. Terminal refusals for this attempt
/// (permanent refusal, the timestamp guard with nothing in flight,
/// a failed ordinary compile) keep the pre-existing whole-list
/// suppression, so a previous pipeline can never leak into those
/// draws. The next bind retries in every case.
const DXIL_BIND_WAIT_LONG: std::time::Duration = std::time::Duration::from_secs(10);
const DXIL_BIND_WAIT_QUIET: std::time::Duration = std::time::Duration::from_millis(25);
const DXIL_BIND_WAIT_BURST: std::time::Duration = std::time::Duration::from_millis(10);
const DXIL_BIND_WAIT_GRACE_BINDS: u64 = 300;
const DXIL_BIND_WAIT_GRACE_PRESENTS: u64 = 300;
/// Absolute caps for the extended frame-aware burst grace (see the
/// policy above): 10x the legacy bounds, still finite, so a workload
/// that never presents a large frame and never stops creating
/// pipelines eventually tightens to the quiet/burst budgets.
const DXIL_BIND_WAIT_GRACE_ABS_BINDS: u64 = 3000;
const DXIL_BIND_WAIT_GRACE_ABS_PRESENTS: u64 = 3000;
/// Pipelines that must have been created since the last observed
/// present for the creation burst to count as still unpresented.
const DXIL_BIND_WAIT_GRACE_BURST_PIPELINES: u64 = 32;
/// Average finalized draws per present (over the presents that
/// advanced between two bind observations) at or above which the
/// intervening frame(s) count as the first large frame.
const DXIL_LARGE_FRAME_DRAWS_PER_PRESENT: u64 = 256;
const DXIL_BIND_WAIT_BURST_WAITERS: usize = 8;
/// Shared screen-wait window between two presents (see the policy
/// above): establishes once per present count, not once per bind.
const DXIL_SCREEN_WAIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(15);

/// `(present count the window belongs to, window end)` for the
/// inter-present screen window; `None` until the first screen bind.
static DXIL_SCREEN_WINDOW: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);

static DXIL_BIND_WAITS_ENTERED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static DXIL_BIND_WAITERS_ACTIVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Pick the bind-wait deadline for one entry into
/// `dxil_retry_deferred_waiting`; see the policy above. Pure so the
/// table can be unit-tested without touching the process counters.
fn dxil_bind_wait_budget(
    bind_ordinal: u64,
    presents: u64,
    concurrent_waiters: usize,
    lasting: bool,
    screen: bool,
    large_frame_seen: bool,
    burst_unpresented: bool,
) -> std::time::Duration {
    if lasting || screen {
        return DXIL_BIND_WAIT_LONG;
    }
    // First large frame presented: startup grace is over at once,
    // legacy and extended alike (see the policy above).
    if !large_frame_seen {
        if bind_ordinal <= DXIL_BIND_WAIT_GRACE_BINDS && presents < DXIL_BIND_WAIT_GRACE_PRESENTS {
            return DXIL_BIND_WAIT_LONG;
        }
        // Extended burst grace: a creation burst is still being
        // presented/bound and no large frame has landed yet. The
        // absolute caps keep this finite (no infinite long waits).
        if burst_unpresented
            && bind_ordinal <= DXIL_BIND_WAIT_GRACE_ABS_BINDS
            && presents <= DXIL_BIND_WAIT_GRACE_ABS_PRESENTS
        {
            return DXIL_BIND_WAIT_LONG;
        }
    }
    if concurrent_waiters > DXIL_BIND_WAIT_BURST_WAITERS {
        DXIL_BIND_WAIT_BURST
    } else {
        DXIL_BIND_WAIT_QUIET
    }
}

/// Default shared allowance of blocking bind-wait per presented frame, in
/// milliseconds. `XENORA_PSO_BIND_WAIT_MS` overrides it; `0` makes every bind
/// poll once and return instead of sleeping. The allowance is shared by every
/// recording thread and refills when the present count advances, so a burst
/// of first binds cannot add up to an unbounded host wait on pipeline
/// compilation while guest-visible state is held. The reference loader
/// measured a 1000 ms per-pipeline budget as roughly 1 fps for about 45 s on
/// a cold cache; 100 ms was fine in play. The per-bind budgets above still
/// apply: this is a shared cap on top of them, never an extension.
const DXIL_BIND_WAIT_ALLOWANCE_DEFAULT_MS: u64 = 100;

fn dxil_bind_wait_allowance_from(var: Option<&str>) -> std::time::Duration {
    match var.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(ms) => std::time::Duration::from_millis(ms),
        None => std::time::Duration::from_millis(DXIL_BIND_WAIT_ALLOWANCE_DEFAULT_MS),
    }
}

fn dxil_bind_wait_allowance() -> std::time::Duration {
    static ALLOWANCE: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *ALLOWANCE.get_or_init(|| {
        let raw = std::env::var_os("XENORA_PSO_BIND_WAIT_MS");
        dxil_bind_wait_allowance_from(raw.as_deref().and_then(|value| value.to_str()))
    })
}

/// Blocking-wait time already spent in the current window, shared by every
/// recording thread. The window belongs to one present count and expires
/// after [`DXIL_BIND_WAIT_ALLOWANCE_WINDOW`] even without a new present, so a
/// stalled present counter cannot refuse binds forever (and the allowance is
/// a rate bound, not a bank that grows with frame rate).
struct DxilBindWaitAllowance {
    presents: Option<u64>,
    started: Option<std::time::Instant>,
    spent: std::time::Duration,
}

/// Wall-clock length of one allowance window. At 1 fps this is the frame
/// itself; at higher rates it keeps the shared bound meaningful instead of
/// multiplying the allowance by the frame rate.
const DXIL_BIND_WAIT_ALLOWANCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

static DXIL_BIND_WAIT_ALLOWANCE: Mutex<DxilBindWaitAllowance> = Mutex::new(DxilBindWaitAllowance {
    presents: None,
    started: None,
    spent: std::time::Duration::ZERO,
});

/// Binds that stopped blocking because this present window's shared
/// allowance was spent. Diagnostic; no decision reads it.
static DXIL_BIND_WAIT_ALLOWANCE_EXHAUSTED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Remaining blocking time in `presents`' window, starting a fresh window
/// when the present count moved. Pure over the state and the explicit
/// allowance so the sharing rule is unit-tested without the global.
fn dxil_bind_wait_allowance_remaining_in(
    state: &mut DxilBindWaitAllowance,
    presents: u64,
    allowance: std::time::Duration,
    now: std::time::Instant,
) -> std::time::Duration {
    let expired = state
        .started
        .is_none_or(|started| now.duration_since(started) >= DXIL_BIND_WAIT_ALLOWANCE_WINDOW);
    if state.presents != Some(presents) || expired {
        state.presents = Some(presents);
        state.started = Some(now);
        state.spent = std::time::Duration::ZERO;
    }
    allowance.saturating_sub(state.spent)
}

fn dxil_bind_wait_allowance_spend_in(
    state: &mut DxilBindWaitAllowance,
    presents: u64,
    waited: std::time::Duration,
    now: std::time::Instant,
) {
    let expired = state
        .started
        .is_none_or(|started| now.duration_since(started) >= DXIL_BIND_WAIT_ALLOWANCE_WINDOW);
    if state.presents != Some(presents) || expired {
        state.presents = Some(presents);
        state.started = Some(now);
        state.spent = std::time::Duration::ZERO;
    }
    state.spent = state.spent.saturating_add(waited);
}

/// Take up to `requested` blocking time from the shared window in one
/// locked step: roll the window, then reserve the pause against it.
///
/// The wait loop used to read the remainder and spend it under two
/// separate lock acquisitions, which (a) took the mutex shared by every
/// recording thread twice per poll and (b) let two waiters each observe
/// the whole remainder and both sleep it -- the cap bounded each wait,
/// not their sum. Reserving the pause while the window is still locked
/// closes both: the caller sleeps exactly what it reserved, and later
/// waiters see only what is left. `None` means the window is spent (the
/// caller returns its documented pending outcome); `Some(0)` is a
/// zero-length request inside a live window.
fn dxil_bind_wait_allowance_take_in(
    state: &mut DxilBindWaitAllowance,
    presents: u64,
    allowance: std::time::Duration,
    requested: std::time::Duration,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    let remaining = dxil_bind_wait_allowance_remaining_in(state, presents, allowance, now);
    if remaining.is_zero() {
        return None;
    }
    let pause = requested.min(remaining);
    dxil_bind_wait_allowance_spend_in(state, presents, pause, now);
    Some(pause)
}

fn dxil_bind_wait_allowance_take(
    presents: u64,
    requested: std::time::Duration,
) -> Option<std::time::Duration> {
    let allowance = dxil_bind_wait_allowance();
    let mut state = DXIL_BIND_WAIT_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dxil_bind_wait_allowance_take_in(
        &mut state,
        presents,
        allowance,
        requested,
        std::time::Instant::now(),
    )
}

/// Test-only after [`dxil_bind_wait_allowance_take`] became the only
/// production entry: the pso bind-wait test spends this present window
/// directly to force the exhausted path.
#[cfg(test)]
fn dxil_bind_wait_allowance_spend(presents: u64, waited: std::time::Duration) {
    let mut state = DXIL_BIND_WAIT_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dxil_bind_wait_allowance_spend_in(&mut state, presents, waited, std::time::Instant::now());
}

/// Drops the shared window between tests: present counts do not advance in a
/// test process, so a spent window would otherwise outlive the test that
/// spent it and tighten every later bind in the same second.
#[cfg(test)]
fn dxil_bind_wait_allowance_reset() {
    let mut state = DXIL_BIND_WAIT_ALLOWANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.presents = None;
    state.started = None;
    state.spent = std::time::Duration::ZERO;
}

fn dxil_bind_wait_allowance_exhausted() -> u64 {
    DXIL_BIND_WAIT_ALLOWANCE_EXHAUSTED.load(std::sync::atomic::Ordering::Relaxed) as u64
}

/// Frame-aware-grace observation state over `milestone_counters`
/// snapshots taken at bind-wait entry. `observe` returns
/// `(large_frame_seen, burst_unpresented)` for the budget pick;
/// `current` re-reads the last verdict without advancing (used when
/// the graphics lock was contended and no snapshot was taken).
#[derive(Default)]
struct DxilBurstGraceTracker {
    /// Last observed `(presents, pipelines_created, draws)`.
    prev: Option<(u64, u64, u64)>,
    /// `pipelines_created` baseline of the last observed present:
    /// creations above it are the still-unpresented burst. Set to the
    /// previous observation's count when presents advance (creations
    /// between that observation and now may partly have been
    /// presented by the intervening small frame -- an approximation
    /// in the grace-extending direction, bounded by the absolute
    /// caps and the large-frame cutoff).
    pipelines_at_last_present: u64,
    large_frame_seen: bool,
}

impl DxilBurstGraceTracker {
    fn burst_unpresented(&self, pipelines_created: u64) -> bool {
        pipelines_created.saturating_sub(self.pipelines_at_last_present)
            >= DXIL_BIND_WAIT_GRACE_BURST_PIPELINES
    }

    fn observe(&mut self, presents: u64, pipelines_created: u64, draws: u64) -> (bool, bool) {
        let Some((prev_presents, prev_pipelines, prev_draws)) = self.prev else {
            // First observation: a burst created before any present
            // is entirely unpresented; after presents have begun, a
            // first snapshot cannot attribute earlier creations.
            self.pipelines_at_last_present = if presents == 0 { 0 } else { pipelines_created };
            self.prev = Some((presents, pipelines_created, draws));
            return (
                self.large_frame_seen,
                self.burst_unpresented(pipelines_created),
            );
        };
        if presents < prev_presents || pipelines_created < prev_pipelines || draws < prev_draws {
            // Counter regression (new graphics context): rebaseline
            // like a fresh tracker, as the scheduler's milestone
            // snapshot does.
            self.large_frame_seen = false;
            self.pipelines_at_last_present = if presents == 0 { 0 } else { pipelines_created };
            self.prev = Some((presents, pipelines_created, draws));
            return (
                self.large_frame_seen,
                self.burst_unpresented(pipelines_created),
            );
        }
        if presents > prev_presents {
            let delta_presents = presents - prev_presents;
            let delta_draws = draws - prev_draws;
            if delta_draws >= DXIL_LARGE_FRAME_DRAWS_PER_PRESENT.saturating_mul(delta_presents) {
                self.large_frame_seen = true;
            }
            self.pipelines_at_last_present = prev_pipelines;
        }
        self.prev = Some((presents, pipelines_created, draws));
        (
            self.large_frame_seen,
            self.burst_unpresented(pipelines_created),
        )
    }

    fn current(&self) -> (bool, bool) {
        let burst = self
            .prev
            .is_some_and(|(_, pipelines, _)| self.burst_unpresented(pipelines));
        (self.large_frame_seen, burst)
    }
}

static DXIL_BURST_GRACE: Mutex<DxilBurstGraceTracker> = Mutex::new(DxilBurstGraceTracker {
    prev: None,
    pipelines_at_last_present: 0,
    large_frame_seen: false,
});

fn dxil_observe_burst_grace(presents: u64, pipelines_created: u64, draws: u64) -> (bool, bool) {
    DXIL_BURST_GRACE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .observe(presents, pipelines_created, draws)
}

fn dxil_current_burst_grace() -> (bool, bool) {
    DXIL_BURST_GRACE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current()
}

/// Cap on per-pipeline present counts recorded after a tightened
/// ordinary bind wait expired still pending-compile (see the policy
/// above). At the cap the map is cleared (counters and later
/// recordings unaffected), following the pending-screen map's shape.
const DXIL_INFLIGHT_MISS_MAX: usize = 4096;

/// Pipeline -> present count of its last tightened-wait expiry
/// (monotonic per pipeline: a recording never moves backwards, as
/// larp's `record_budget_miss` CAS-max publishes).
static DXIL_INFLIGHT_MISSED: Mutex<BTreeMap<Slot86DeferredRetryKey, u64>> =
    Mutex::new(BTreeMap::new());

/// Whether a tightened ordinary bind may skip re-waiting because the
/// same pipeline already missed its budgeted wait at this present
/// (larp `budgeted_wait` `SkipInFlight`). Pure so the table is
/// unit-tested without the static. Only the tightened post-grace
/// budget qualifies: lasting/screen/grace binds hold the long wait
/// (`budget == DXIL_BIND_WAIT_LONG`) and are never skipped, however
/// often they missed.
fn dxil_should_skip_inflight_wait(
    budget: std::time::Duration,
    lasting: bool,
    screen: bool,
    missed_present: Option<u64>,
    presents: u64,
) -> bool {
    !lasting
        && !screen
        && budget < DXIL_BIND_WAIT_LONG
        && missed_present.is_some_and(|missed| presents <= missed)
}

/// Records `presents` for `key` in `map`, keeping the largest count
/// (monotonic, larp `record_budget_miss`); clears the map first when
/// a new key would pass the cap. Pure over the map for tests.
fn dxil_note_inflight_miss_in(
    map: &mut BTreeMap<Slot86DeferredRetryKey, u64>,
    key: Slot86DeferredRetryKey,
    presents: u64,
) {
    if map.len() >= DXIL_INFLIGHT_MISS_MAX && !map.contains_key(&key) {
        map.clear();
    }
    let entry = map.entry(key).or_insert(presents);
    *entry = (*entry).max(presents);
}

fn dxil_inflight_missed_present(key: &Slot86DeferredRetryKey) -> Option<u64> {
    DXIL_INFLIGHT_MISSED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .copied()
}

fn dxil_note_inflight_miss(key: &Slot86DeferredRetryKey, presents: u64) {
    let mut map = DXIL_INFLIGHT_MISSED.lock().unwrap_or_else(|e| e.into_inner());
    dxil_note_inflight_miss_in(&mut map, *key, presents);
}

/// Drops `key`'s recorded miss (promotion/permanent refusal): a
/// later object reusing the guest address must not inherit it.
fn dxil_clear_inflight_miss(key: &Slot86DeferredRetryKey) {
    DXIL_INFLIGHT_MISSED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
}

/// The deadline for one screen bind under the shared inter-present
/// window: the earlier of the bind's own long-wait deadline and the
/// window end for `presents`. The first screen bind at a present
/// count establishes the window end (`now + DXIL_SCREEN_WAIT_WINDOW`);
/// later binds at the same count reuse it, so a bind arriving near
/// the end gets only what is left of the window, and a bind after
/// expiry gets a deadline already in the past (see the policy
/// above). A different present count starts a new window. Pure over
/// the window slot so the table is unit-tested without the static.
fn dxil_screen_wait_deadline(
    window: &mut Option<(u64, std::time::Instant)>,
    presents: u64,
    now: std::time::Instant,
    per_bind_deadline: std::time::Instant,
) -> std::time::Instant {
    let window_end = match *window {
        Some((p, end)) if p == presents => end,
        _ => {
            let end = now + DXIL_SCREEN_WAIT_WINDOW;
            *window = Some((presents, end));
            end
        }
    };
    per_bind_deadline.min(window_end)
}

/// One in-flight bind waiter. Entering snapshots this wait's 1-based
/// ordinal and the concurrent-waiter count (including itself) used by
/// `dxil_bind_wait_budget`; dropping (on every return path) releases
/// the waiter slot so later snapshots stay accurate.
/// The pending-compile outcomes `dxil_retry_deferred_waiting` can
/// poll on (everything except a promotion or a permanent refusal,
/// both terminal for the wait).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxilPendingRetry {
    /// Nothing is compiling right now: either a compile is in flight
    /// (the registry says so) or the timestamp guard after a failed
    /// compilation still covers this entry.
    RefusedRecent,
    /// The shared retry window/bank is spent; admission refills
    /// with time.
    BudgetExhausted,
    /// An inline compile on a binding thread was refused (its
    /// failure timestamp is recorded, spacing any retry).
    Failed,
}

/// Whether a pending-compile outcome keeps `dxil_retry_deferred_waiting`
/// polling until its deadline instead of dropping this bind. Pure
/// (deadline passage is passed in) so the screen/ordinary table is
/// unit-tested without real compiles or sleeps.
///
/// - `BudgetExhausted` waits for every class (pre-existing): the
///   window refills with time, so admission can land on this bind.
/// - `RefusedRecent` waits while a compile is in flight for every
///   class (pre-existing). The screen class additionally waits out
///   the timestamp guard with nothing in flight: the guard expiry
///   turns the next poll into an inline compile (or a promotion of
///   a landed prewarm), so dropping at the guard would skip a
///   screen pass whose pipeline is merely between attempts.
/// - `Failed` drops immediately for ordinary pipelines
///   (pre-existing). The screen class waits it out too: a failed
///   inline compile records the guard timestamp, so the following
///   polls space retries by that guard (at most ~40 attempts over
///   the 10 s screen wait, and gate failures return at once)
///   instead of losing a one-time screen pass to a transient
///   refusal (e.g. no backend installed yet at the first attempt).
///
/// Every branch stops once the deadline has passed. Permanent
/// refusals never reach this predicate.
fn dxil_retry_should_wait(
    screen: bool,
    pending: DxilPendingRetry,
    in_flight: bool,
    deadline_passed: bool,
) -> bool {
    if deadline_passed {
        return false;
    }
    match pending {
        DxilPendingRetry::BudgetExhausted => true,
        DxilPendingRetry::RefusedRecent => in_flight || screen,
        DxilPendingRetry::Failed => screen,
    }
}

struct DxilBindWaiterGuard;

impl DxilBindWaiterGuard {
    fn enter() -> (Self, u64, usize) {
        use std::sync::atomic::Ordering;
        let ordinal = (DXIL_BIND_WAITS_ENTERED.fetch_add(1, Ordering::Relaxed) + 1) as u64;
        let concurrent = DXIL_BIND_WAITERS_ACTIVE.fetch_add(1, Ordering::Relaxed) + 1;
        (Self, ordinal, concurrent)
    }
}

impl Drop for DxilBindWaiterGuard {
    fn drop(&mut self) {
        DXIL_BIND_WAITERS_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Bind-time wait for a deferred pipeline (larp `pipeline/make.rs`
/// `ready`, called from `draw.rs` `host_pipeline` at draw prepare): a
/// pipeline that is merely being made is waited for, never dropped
/// sight unseen. "Being made" here means the retry entry's `in_flight`
/// claim is held -- by a background prewarm worker compiling the
/// creation-time snapshot off the guest thread (`SLOT86_PREWARM_POOL`
/// in `pso.rs`, the common case: the compile normally landed long
/// before the first bind) or by another binding thread's inline retry
/// -- or the shared retry window/bank is spent (`BudgetExhausted` --
/// the reservation takes the whole window up front, so concurrent
/// first binds routinely lose that race). Poll briefly (no locks held
/// while sleeping; the worker needs only the retry registry and the
/// graphics lock to compile and park its result, a binding thread
/// needs brief Objects/graphics locks to promote) until the object is
/// promoted, a retry attempt runs to a definite outcome, or the
/// bounded deadline from `dxil_bind_wait_budget` passes (10 s during
/// startup/burst grace and for lasting/screen pipelines, 25/10 ms for
/// ordinary binds after grace; a screen bind's deadline is additionally
/// capped by the shared inter-present window; see the policy above). The deadline bounds a
/// pathological hang (a compiling thread that never finishes) and,
/// after grace, keeps one slow compile from parking the binding guest
/// thread while the frame continues without this draw; permanent
/// refusals return immediately as before, exactly as larp drops
/// only pipelines that cannot be made. For ordinary/lasting
/// pipelines a failed compilation and the timestamp guard after one
/// (nothing in flight) also return immediately: that bind drops
/// exactly as before (the next bind after the guard retries),
/// preserving the guard contract the pso retry tests assert. The
/// screen class is the one exception (see `dxil_retry_should_wait`):
/// guard and failed-compile outcomes keep polling inside the
/// screen long wait, and a screen wait that still expires re-queues
/// the pipeline for its next bind and counts the drop loudly
/// (`[PHOENIX-SCREEN-DRAW]`) instead of dropping it silently.
fn dxil_retry_deferred_waiting(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    list: u64,
    pipeline: u64,
    device: u64,
) -> Slot86RetryOutcome {
    // Brief promotion check under the Objects lock: the thread that was
    // compiling may have promoted the object in place (and removed its
    // retry entry) while we waited, which a retry call would then
    // report as a permanent refusal. `Promoted`/`Failed` are terminal;
    // a still-deferred object falls through to the retry attempt.
    let promoted_or_failed = |objects: &Mutex<Objects>| -> Option<Slot86RetryOutcome> {
        let o = objects.lock().unwrap();
        match o.0.get(&pipeline) {
            Some(p)
                if p.kind == Kind::Rdna2Pipeline
                    && p.handle != GraphicsHandle::NULL
                    && p.parent == Some(device) =>
            {
                Some(Slot86RetryOutcome::Promoted(p.handle))
            }
            Some(p) if p.kind == Kind::DxilPipeline => None,
            _ => Some(Slot86RetryOutcome::Failed(
                "deferred pipeline object changed or released while waiting".into(),
            )),
        }
    };
    let retry_key = slot86_deferred_retry_key(objects, pipeline);
    // Snapshot the bounded-wait signals once at entry (no locks are held
    // across the poll loop below): this wait's ordinal and the
    // concurrent-waiter count, the lasting and screen classifications
    // from the retry snapshot when one is recorded (a snapshot-less
    // entry takes the ordinary path and still returns its refusal
    // immediately), and the graphics present count. The present
    // count uses `try_lock`:
    // an in-flight compile holding the graphics lock must not extend
    // this wait before its deadline even starts, so a contended read
    // falls back to 0 and the bind-count bound alone governs grace.
    // A successful read also advances the frame-aware grace tracker
    // (large-frame / unpresented-burst verdicts, see the policy); a
    // contended read leaves the tracker untouched and reuses its
    // last verdict.
    let (_waiter_guard, bind_ordinal, concurrent_waiters) = DxilBindWaiterGuard::enter();
    let (lasting, screen) = SLOT86_DEFERRED_RETRIES
        .lock()
        .map(|retries| {
            retries
                .get(&retry_key)
                .and_then(|entry| entry.snapshot.as_ref())
                .map_or((false, false), |snapshot| {
                    (slot86_snapshot_is_lasting(snapshot), snapshot.screen)
                })
        })
        .unwrap_or((false, false));
    let milestones = state
        .graphics
        .try_lock()
        .map(|g| g.milestone_counters())
        .ok();
    let presents = milestones.map(|m| m.0).unwrap_or(0);
    let (large_frame_seen, burst_unpresented) = match milestones {
        Some((p, pipelines_created, draws)) => {
            dxil_observe_burst_grace(p, pipelines_created, draws)
        }
        None => dxil_current_burst_grace(),
    };
    let entered = std::time::Instant::now();
    let budget = dxil_bind_wait_budget(
        bind_ordinal,
        presents,
        concurrent_waiters,
        lasting,
        screen,
        large_frame_seen,
        burst_unpresented,
    );
    let mut deadline = entered + budget;
    // Same-present skip (see the policy): evaluated once at entry.
    // It never bypasses the loop's first poll -- promotion of a
    // landed prewarm and the inline claim/fallback in
    // `slot86_retry_deferred_on_bind` still run -- it only drops at
    // the first still-pending outcome instead of sleeping until
    // this bind's own tightened deadline.
    let skip_inflight = dxil_should_skip_inflight_wait(
        budget,
        lasting,
        screen,
        dxil_inflight_missed_present(&retry_key),
        presents,
    );
    if screen {
        // Cap by the shared inter-present window (see the policy):
        // the lock is held only to establish/reuse the window end,
        // never across the poll loop below.
        let mut window = DXIL_SCREEN_WINDOW.lock().unwrap();
        deadline = dxil_screen_wait_deadline(&mut window, presents, entered, deadline);
    }
    // The screen wait/drop lines are counted once per bind: the
    // first poll that decides to keep waiting increments the wait
    // counter; a screen stop after the deadline increments the
    // pending-drop counter at the stop (see the arms below).
    let mut screen_wait_counted = false;
    let mut note_screen_wait = |detail: &str| {
        if screen && !screen_wait_counted {
            screen_wait_counted = true;
            dxil_screen_draw_count(&DXIL_SCREEN_DRAW_WAITS, "wait", list, pipeline, detail);
        }
    };
    loop {
        if let Some(outcome) = promoted_or_failed(objects) {
            if matches!(outcome, Slot86RetryOutcome::Promoted(_)) {
                dxil_clear_inflight_miss(&retry_key);
            }
            return outcome;
        }
        match slot86_retry_deferred_on_bind(state, objects, pipeline, device) {
            Slot86RetryOutcome::RefusedRecent => {
                // Distinguish being-made (a prewarm worker or another
                // binding thread is compiling: wait for its result) from
                // the timestamp guard after a failed compilation
                // (nothing in flight: drop this bind as before; a later
                // bind retries). The screen class waits out the guard
                // too (`dxil_retry_should_wait`): its next poll after
                // expiry compiles inline or promotes a landed prewarm.
                let in_flight = SLOT86_DEFERRED_RETRIES
                    .lock()
                    .map(|retries| retries.get(&retry_key).is_some_and(|entry| entry.in_flight))
                    .unwrap_or(false);
                if !dxil_retry_should_wait(
                    screen,
                    DxilPendingRetry::RefusedRecent,
                    in_flight,
                    std::time::Instant::now() >= deadline,
                ) || skip_inflight
                {
                    // Record the miss only when a compile was actually
                    // in flight (a budgeted wait expired, or the
                    // same-present skip is dropping this repeat bind);
                    // a timestamp-guard drop with nothing in flight
                    // spent no wait and records nothing, as in larp.
                    if in_flight && !screen {
                        dxil_note_inflight_miss(&retry_key, presents);
                    }
                    if screen {
                        // Long wait expired still pending-compile:
                        // keep the pipeline queued for its next bind
                        // and count the drop loudly, never silently.
                        slot86_requeue_screen_after_pending_drop(state, objects, pipeline);
                        dxil_screen_draw_count(
                            &DXIL_SCREEN_DRAW_PENDING_DROPS,
                            "pending-drop",
                            list,
                            pipeline,
                            "long wait expired; pipeline re-queued for next bind",
                        );
                    }
                    return Slot86RetryOutcome::RefusedRecent;
                }
                // Shared per-present allowance: the bind stops blocking
                // once this window's pool is spent. The compile above stays
                // queued (the poll promoted it to the bind-waited lane), and
                // the guest retries on its next bind; no success is
                // fabricated here. One locked take reserves the pause, so
                // concurrent binds cannot each sleep the same remainder.
                let requested = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(2));
                let Some(pause) = dxil_bind_wait_allowance_take(presents, requested) else {
                    DXIL_BIND_WAIT_ALLOWANCE_EXHAUSTED
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if in_flight && !screen {
                        dxil_note_inflight_miss(&retry_key, presents);
                    }
                    return Slot86RetryOutcome::RefusedRecent;
                };
                note_screen_wait("pending-compile");
                std::thread::sleep(pause);
            }
            Slot86RetryOutcome::BudgetExhausted => {
                // The shared window/bank refills with time (and the
                // holder refunds/promotes when its compile finishes):
                // wait for admission instead of dropping the bind.
                if !dxil_retry_should_wait(
                    screen,
                    DxilPendingRetry::BudgetExhausted,
                    false,
                    std::time::Instant::now() >= deadline,
                ) || skip_inflight
                {
                    if !screen {
                        dxil_note_inflight_miss(&retry_key, presents);
                    }
                    if screen {
                        slot86_requeue_screen_after_pending_drop(state, objects, pipeline);
                        dxil_screen_draw_count(
                            &DXIL_SCREEN_DRAW_PENDING_DROPS,
                            "pending-drop",
                            list,
                            pipeline,
                            "retry budget exhausted at long-wait deadline; pipeline re-queued for next bind",
                        );
                    }
                    return Slot86RetryOutcome::BudgetExhausted;
                }
                let requested = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(2));
                let Some(pause) = dxil_bind_wait_allowance_take(presents, requested) else {
                    DXIL_BIND_WAIT_ALLOWANCE_EXHAUSTED
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Slot86RetryOutcome::BudgetExhausted;
                };
                note_screen_wait("retry-budget");
                std::thread::sleep(pause);
            }
            Slot86RetryOutcome::Failed(reason) => {
                // Ordinary pipelines drop on a failed inline compile
                // exactly as before. The screen class keeps polling
                // inside its long wait (`dxil_retry_should_wait`):
                // the failure recorded the guard timestamp, so the
                // next polls space the retry by that guard and a
                // transient refusal (no backend yet at the first
                // attempt) can still land on this bind.
                if !dxil_retry_should_wait(
                    screen,
                    DxilPendingRetry::Failed,
                    false,
                    std::time::Instant::now() >= deadline,
                ) {
                    if screen {
                        slot86_requeue_screen_after_pending_drop(state, objects, pipeline);
                        dxil_screen_draw_count(
                            &DXIL_SCREEN_DRAW_PENDING_DROPS,
                            "pending-drop",
                            list,
                            pipeline,
                            "compile repeatedly refused within long wait; pipeline re-queued for next bind",
                        );
                    }
                    return Slot86RetryOutcome::Failed(reason);
                }
                let requested = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(2));
                let Some(pause) = dxil_bind_wait_allowance_take(presents, requested) else {
                    DXIL_BIND_WAIT_ALLOWANCE_EXHAUSTED
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if screen {
                        slot86_requeue_screen_after_pending_drop(state, objects, pipeline);
                        dxil_screen_draw_count(
                            &DXIL_SCREEN_DRAW_PENDING_DROPS,
                            "pending-drop",
                            list,
                            pipeline,
                            "wait allowance exhausted; pipeline re-queued for next bind",
                        );
                    }
                    return Slot86RetryOutcome::Failed(reason);
                };
                note_screen_wait("compile-failed-retry");
                std::thread::sleep(pause);
            }
            Slot86RetryOutcome::RefusedPermanent(reason) => {
                // A concurrent promotion removes the retry entry, which
                // reads as "no retry snapshot recorded" here; prefer the
                // promoted object when it landed between the check above
                // and this attempt.
                if let Some(Slot86RetryOutcome::Promoted(handle)) = promoted_or_failed(objects) {
                    dxil_clear_inflight_miss(&retry_key);
                    return Slot86RetryOutcome::Promoted(handle);
                }
                dxil_clear_inflight_miss(&retry_key);
                return Slot86RetryOutcome::RefusedPermanent(reason);
            }
            other => {
                if matches!(other, Slot86RetryOutcome::Promoted(_)) {
                    dxil_clear_inflight_miss(&retry_key);
                }
                return other;
            }
        }
    }
}

fn dxil_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    use crate::graphics::GraphicsCommand as C;
    let mut o = objects.lock().unwrap();
    let list_obj =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .ok_or(FAULT)?;
    let list_handle = list_obj.handle;
    let dxil_mode = list_obj.dxil_mode;
    let dxil_suppressed = list_obj.dxil_suppressed;
    let multi_target = list_obj.multi_target;
    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
    match name {
        "ListDxilPipeline" => {
            let (kind, handle, dxil_pipeline) = {
                let p =
                    o.0.get(&a.rdx)
                        .filter(|x| {
                            matches!(x.kind, Kind::DxilPipeline | Kind::Rdna2Pipeline)
                                && x.parent == Some(device)
                        })
                        .ok_or(FAULT)?;
                (p.kind, p.handle, p.dxil_pipeline)
            };
            if kind == Kind::Rdna2Pipeline {
                dxil_clear_pending_screen(a.rcx);
                dxil_clear_pending_drop(a.rcx);
                let list = o.0.get_mut(&a.rcx).unwrap();
                list.dxil_mode = false;
                list.dxil_suppressed = false;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .cmd_set_pipeline_state(list_handle, handle)
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            // Deferred (recorded, uncompiled) pipeline: SLOT86_RETRY_ON_BIND
            // (pso.rs, from larp `pipeline/make.rs` `ready`) -- promote the
            // background prewarm compile queued at creation when it has
            // landed, wait boundedly for it while it is still running, or
            // retry the native compilation once on this binding thread
            // within the shared budget as the fallback, instead of
            // dropping the draw sight unseen. The Objects lock is dropped
            // first: compilation must not run under it (SLOT86_HOLD), and
            // the retry helper re-validates the object and device under
            // brief fresh locks. Success promotes the object in place to
            // a compiled `Rdna2Pipeline` and binds normally below; every
            // refusal (permanently refused at creation, refused recently
            // under the timestamp guard, shared budget spent, or the
            // retry compilation itself refused) drops the bind, counted
            // loudly, and nothing is recorded for the refused pipeline.
            // Scope splits by outcome (see
            // `dxil_bind_drop_is_per_draw_pending`): a pending-compile
            // expiry drops only draws for this pipeline on this list,
            // terminal-for-this-attempt refusals suppress the whole
            // list as before. The guest keeps running either way.
            let Some(id) = dxil_pipeline else {
                drop(o);
                // Wait out a merely-being-made pipeline (another thread
                // compiling, or the shared retry window spent) instead
                // of dropping this bind: see dxil_retry_deferred_waiting.
                let outcome = dxil_retry_deferred_waiting(state, objects, a.rcx, a.rdx, device);
                // Drop-scope signals before the outcome is consumed
                // and before re-taking the Objects lock: the registry
                // lock is taken briefly with no Objects lock held (the
                // waiting loop's lock order). `in_flight` is the
                // snapshot at this drop decision (see
                // `dxil_bind_drop_is_per_draw_pending` for the
                // landed-in-the-gap fallback).
                let pipeline_is_screen = dxil_pipeline_is_screen(objects, a.rdx);
                let per_draw_pending = dxil_bind_drop_is_per_draw_pending(
                    &outcome,
                    dxil_pipeline_compile_in_flight(objects, a.rdx),
                    pipeline_is_screen,
                );
                let (promoted, reason) = match outcome {
                    Slot86RetryOutcome::Promoted(handle) => {
                        (Some(handle), "retry succeeded".to_owned())
                    }
                    Slot86RetryOutcome::RefusedPermanent(reason) => {
                        (None, format!("permanently refused: {reason}"))
                    }
                    Slot86RetryOutcome::RefusedRecent => (
                        None,
                        "retry refused recently (timestamp guard) or in flight".to_owned(),
                    ),
                    Slot86RetryOutcome::BudgetExhausted => {
                        (None, "shared retry budget exhausted".to_owned())
                    }
                    Slot86RetryOutcome::Failed(reason) => {
                        (None, format!("retry compilation refused: {reason}"))
                    }
                };
                let screen_pending = promoted.is_none() && pipeline_is_screen;
                let mut o = objects.lock().unwrap();
                if let Some(handle) = promoted {
                    let promoted_live = o.0.get(&a.rdx).is_some_and(|p| {
                        p.kind == Kind::Rdna2Pipeline
                            && p.handle == handle
                            && p.parent == Some(device)
                    });
                    if promoted_live {
                        dxil_clear_pending_screen(a.rcx);
                        dxil_clear_pending_drop(a.rcx);
                        let list = o.0.get_mut(&a.rcx).unwrap();
                        list.dxil_mode = false;
                        list.dxil_suppressed = false;
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .cmd_set_pipeline_state(list_handle, handle)
                            .map_err(|_| FAULT)?;
                        return Ok(0);
                    }
                }
                let reason = if promoted.is_some() {
                    "retry succeeded but the object changed before bind".to_owned()
                } else {
                    reason
                };
                let drop_scope = if per_draw_pending && promoted.is_none() {
                    "per-draw-pending"
                } else {
                    "whole-list"
                };
                dxil_drop_trace(&DXIL_DEFERRED_BIND_DROPS, |total| {
                    format!(
                        "[SLOT86-DEFERRED-BIND] list={:#x} pipeline={:#x} dropped scope={drop_scope} reason={reason} total={total}",
                        a.rcx, a.rdx
                    )
                });
                // Fence contract for every drop in this file (deferred
                // bind above, suppressed draws, MRT suppression): the
                // drop is record-time only -- nothing is recorded for
                // this list's draws, the list still closes and submits
                // normally, so queue-order fence signals recorded after
                // the submission still land (the pump retires the
                // list, then pays each queued Signal job and syncs its
                // completed-value cell). Never turn a dxil drop into a
                // submission abort or an execution failure here: that
                // would strand the guest's fence waiters. (The residual
                // cannot-encode poison path lives in the graphics
                // pump/queue-signal code, outside this file.)
                // A screen-class pipeline still pending-compile after
                // its long wait (counted loudly in
                // `dxil_retry_deferred_waiting` and re-queued there
                // for its next bind) is remembered against this list
                // so its dropped draws below are attributed to the
                // screen class.
                if screen_pending {
                    dxil_note_pending_screen(a.rcx, a.rdx);
                }
                let list = o.0.get_mut(&a.rcx).unwrap();
                list.dxil_mode = false;
                if per_draw_pending && promoted.is_none() {
                    // Pending-compile expiry: drop only draws for this
                    // pipeline on this list. Do NOT set
                    // `dxil_suppressed` -- that flag kills every draw
                    // on the list until a successful rebind, including
                    // draws bound to other compiled pipelines. The
                    // per-draw record is consumed by `ListDxilDraw`
                    // below (this file); `ListDrawIndexed` in
                    // `list_batch.rs` needs the same check as the
                    // documented follow-up (see `DXIL_PENDING_DROP_BY_LIST`).
                    dxil_note_pending_drop(a.rcx, a.rdx);
                    list.dxil_suppressed = false;
                } else {
                    // Terminal for this attempt: whole-list suppression
                    // exactly as before, superseding any earlier
                    // per-draw pending record for this list.
                    dxil_clear_pending_drop(a.rcx);
                    list.dxil_suppressed = true;
                }
                return Ok(0);
            };
            dxil_clear_pending_screen(a.rcx);
            dxil_clear_pending_drop(a.rcx);
            let list = o.0.get_mut(&a.rcx).unwrap();
            list.dxil_mode = true;
            list.dxil_suppressed = false;
            state
                .graphics
                .lock()
                .unwrap()
                .record_provisioned_dxil(list_handle, C::SetProvisionedDxilPipeline { id })
                .map_err(|_| FAULT)?;
            Ok(0)
        }
        "ListDxilRoot" => {
            let rs = o.0.get(&a.rdx).ok_or(FAULT)?;
            if rs.parent != Some(device) {
                return Err(FAULT);
            }
            let mut g = state.graphics.lock().unwrap();
            match rs.kind {
                Kind::EmptyRoot => g
                    .record_provisioned_dxil(list_handle, C::SetProvisionedDxilRoot)
                    .map_err(|_| FAULT)?,
                Kind::RootSignature => g
                    .cmd_set_graphics_root_signature(list_handle, rs.handle)
                    .map_err(|_| FAULT)?,
                _ => return Err(FAULT),
            }
            Ok(0)
        }
        "ListDxilTopology" => {
            // Console topologies: 4 triangle list, 5 triangle strip,
            // 6 triangle fan, 17 rectangles, 18 line loop, 19 quads,
            // 20 quad strip. All but the strip execute as triangle
            // lists (see cmd_set_primitive_topology); a strip draw is
            // recorded with its raw count and expanded at draw
            // staging (see `triangle_strip_positions`), never recorded
            // here with the wrong triangle order. In provisioned-DXIL
            // mode the topology command is the legacy single-triangle
            // marker and strip handling is unchanged there.
            if !matches!(a.rdx, 4 | 5 | 6 | 17 | 18 | 19 | 20) {
                return Err(FAULT);
            }
            dxil_rect_note_topology(a.rcx, a.rdx as u32);
            dxil_note_strip_topology(a.rcx, a.rdx as u32);
            let mut g = state.graphics.lock().unwrap();
            if dxil_mode {
                g.record_provisioned_dxil(list_handle, C::SetProvisionedDxilTopology)
                    .map_err(|_| FAULT)?;
            } else {
                g.cmd_set_primitive_topology(list_handle, a.rdx as u32)
                    .map_err(|_| FAULT)?;
            }
            Ok(0)
        }
        "ListDxilTarget" => {
            let num_rtv = a.rdx as u32;
            let single_handle = a.r9 as u32;
            let dsv_ptr = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            if num_rtv > 8 || single_handle > 1 || (dxil_mode && num_rtv == 0) {
                // More than eight targets (or an unsupported descriptor-array
                // shape) has no recording path, and a zero-target DXIL bind
                // fits neither the single-target provisioned recording nor
                // the 2..=8 colour bind below. Suppress this list's draws
                // instead of faulting the guest; nothing is recorded, so a
                // previous single-target binding cannot leak into the frame.
                // Two to eight targets resolve through the shared path
                // below in both modes (see the bind at the end).
                dxil_drop_trace(&DXIL_MRT_SUPPRESSES, |total| {
                    format!(
                        "[PHOENIX-MRT-SUPPRESS] list={:#x} rtv={num_rtv} mode={} total={total}",
                        a.rcx,
                        if dxil_mode { "dxil" } else { "state" }
                    )
                });
                let list = o.0.get_mut(&a.rcx).unwrap();
                list.dxil_suppressed = false;
                list.multi_target = true;
                return Ok(0);
            }
            if dxil_mode && num_rtv == 1 && (a.r8 == 0 || dsv_ptr != 0) {
                // The single-target DXIL recording carries no depth target.
                // Multi-target DXIL binds resolve depth below and pass it
                // to bind_color_targets exactly like the state path.
                return Err(FAULT);
            }
            // A single-target bind clears any earlier multi-target suppression.
            o.0.get_mut(&a.rcx).unwrap().multi_target = false;
            let target_handle;
            let mut depth_handle = None;
            let mut colors = Vec::with_capacity(num_rtv as usize);
            let mut first_heap = None;
            for index in 0..u64::from(num_rtv) {
                if a.r8 == 0 {
                    return Err(FAULT);
                }
                let token = if single_handle == 1 {
                    m.read_u64(a.r8)
                        .map_err(ExitReason::MemoryFault)?
                        .checked_add(index * RTV_INCREMENT)
                        .ok_or(FAULT)?
                } else {
                    m.read_u64(a.r8.checked_add(index * 8).ok_or(FAULT)?)
                        .map_err(ExitReason::MemoryFault)?
                };
                let (hp, i) = rtv_slot(&o, token).ok_or(FAULT)?;
                if single_handle == 1 && *first_heap.get_or_insert(hp) != hp {
                    return Err(FAULT);
                }
                let heap =
                    o.0.get(&hp)
                        .filter(|x| x.parent == Some(device))
                        .and_then(|x| x.rtv.as_ref())
                        .filter(|r| r.heap_type == 2)
                        .ok_or(FAULT)?;
                let (ptr, handle) = heap.slots[i].ok_or(FAULT)?;
                if ptr != 0 {
                    rtv_slot_resource_lifetime(&o, hp, i, ptr, handle, device)?;
                    colors.push(handle);
                } else if num_rtv > 1 {
                    return Err(FAULT);
                }
            }
            target_handle = colors.first().copied();
            if dsv_ptr != 0 {
                let dsv_token = m.read_u64(dsv_ptr).map_err(ExitReason::MemoryFault)?;
                let (hp, i) = rtv_slot(&o, dsv_token).ok_or(FAULT)?;
                let heap = o
                    .0
                    .get(&hp)
                    .filter(|x| {
                        x.parent == Some(device) && x.rtv.as_ref().is_some_and(|r| r.heap_type == 3)
                    })
                    .ok_or(FAULT)?;
                let (ptr, handle) = heap.rtv.as_ref().unwrap().slots[i].ok_or(FAULT)?;
                if ptr != 0 {
                    rtv_slot_resource_lifetime(&o, hp, i, ptr, handle, device)?;
                    depth_handle = Some(handle);
                }
            }
            let mut g = state.graphics.lock().unwrap();
            if colors.len() > 1 {
                if let Err(error) = g.bind_color_targets(list_handle, &colors, depth_handle) {
                    // The full MRT bind failed; before suppressing the
                    // list's draws, degrade in steps instead of dropping
                    // every draw. `bind_color_targets` accepts colour
                    // targets only from the committed-resource registry
                    // and the depth target only from the MSAA registry,
                    // so the common failures are an untranslated depth
                    // (a committed depth texture absent from the MSAA
                    // registry) or a placement-only colour. Retrying
                    // without depth keeps every colour target; the
                    // single-target binds then keep at least the first
                    // colour (the V368 bind also accepts MSAA-registry
                    // colours and clears any stale depth target). Only
                    // when every form fails are draws suppressed, as
                    // before. A failed bind records nothing, so the
                    // retries cannot partially record.
                    let fallback = if g.bind_color_targets(list_handle, &colors, None).is_ok() {
                        Some("mrt-without-depth")
                    } else if g
                        .phoenix_v368_set_targets(list_handle, colors.first().copied(), None)
                        .is_ok()
                    {
                        Some("single-v368")
                    } else if g
                        .cmd_set_render_targets(
                            list_handle,
                            colors.first().copied(),
                            [0, 0, 0, 255],
                        )
                        .is_ok()
                    {
                        Some("single-state")
                    } else {
                        None
                    };
                    match fallback {
                        Some(kind) => {
                            dxil_drop_trace(&DXIL_MRT_BIND_ERRORS, |total| {
                                format!(
                                    "[PHOENIX-MRT-FALLBACK] list={:#x} rtv={num_rtv} reason={error:?} fallback={kind} total={total}",
                                    a.rcx
                                )
                            });
                        }
                        None => {
                            dxil_drop_trace(&DXIL_MRT_BIND_ERRORS, |total| {
                                format!(
                                    "[PHOENIX-MRT-SUPPRESS] list={:#x} rtv={num_rtv} reason={error:?} total={total}",
                                    a.rcx
                                )
                            });
                            o.0.get_mut(&a.rcx).unwrap().multi_target = true;
                        }
                    }
                }
            } else if dxil_mode {
                g.record_provisioned_dxil(
                    list_handle,
                    C::SetProvisionedDxilTarget {
                        target: target_handle.ok_or(FAULT)?,
                    },
                )
                .map_err(|_| FAULT)?;
            } else {
                if std::env::var_os("XENORA_PHOENIX_V36_8_ATTACHMENTS").is_some_and(|v| v == "1") {
                    g.phoenix_v368_set_targets(list_handle, target_handle, depth_handle)
                        .map_err(|e| {
                            eprintln!("[PHOENIX-V36.8-OM-REJECT] {e:?}");
                            FAULT
                        })?;
                } else {
                    g.cmd_set_render_targets(list_handle, target_handle, [0, 0, 0, 255])
                        .map_err(|_| FAULT)?;
                }
            }
            Ok(0)
        }
        "ListDxilDraw" => {
            let start_instance = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            // Triangle-strip draws record with their raw vertex count;
            // the recorded `SetPrimitiveTopology` state expands them
            // at staging. Counted here (after the suppression check
            // below decides this draw is recorded at all).
            let strip_topology = dxil_list_is_strip_topology(a.rcx);
            let rect_topology = dxil_list_is_rect_topology(a.rcx);
            if rect_topology {
                dxil_rect_count(&DXIL_RECT_DRAWS_ATTEMPTED, "draw-attempted", a.rcx);
            }
            // Per-draw pending drop (see `DXIL_PENDING_DROP_BY_LIST`):
            // this list's last deferred bind expired still
            // pending-compile, so a draw arriving now is for that
            // pipeline. Drop only this draw, counted loudly, instead
            // of recording it against whatever pipeline state preceded
            // the failed bind. The list is not whole-list suppressed,
            // so a later successful bind records normally again; the
            // record is cleared by every successful bind (above) and
            // filtered/cleared here when the pipeline is no longer a
            // deferred pipeline on this device.
            let pending_recorded = dxil_pending_drop(a.rcx);
            let pending_pipeline = pending_recorded.filter(|&pipeline| {
                o.0.get(&pipeline)
                    .is_some_and(|p| p.kind == Kind::DxilPipeline && p.parent == Some(device))
            });
            if pending_recorded.is_some() && pending_pipeline.is_none() {
                dxil_clear_pending_drop(a.rcx);
            }
            if let Some(pipeline) = pending_pipeline {
                if rect_topology {
                    dxil_rect_count(&DXIL_RECT_DRAWS_DROPPED, "draw-dropped-pending", a.rcx);
                }
                if dxil_pending_screen(a.rcx) == Some(pipeline) {
                    dxil_screen_draw_count(
                        &DXIL_SCREEN_DRAWS_DROPPED,
                        "draw-pending-drop",
                        a.rcx,
                        pipeline,
                        "screen pipeline pending-compile; pipeline queued for next bind",
                    );
                }
                dxil_drop_trace(&DXIL_PENDING_DRAW_DROPS, |total| {
                    format!(
                        "[PHOENIX-LIST-DRAW-DROP] list={:#x} reason=pending-pipeline-bind-expiry pipeline={pipeline:#x} total={total}",
                        a.rcx
                    )
                });
                return Ok(0);
            }
            if dxil_suppressed || multi_target {
                if rect_topology {
                    dxil_rect_count(&DXIL_RECT_DRAWS_DROPPED, "draw-dropped-suppressed", a.rcx);
                }
                // Uncompiled pipeline or multi-target output bound earlier on
                // this list: drop the draw rather than record it against
                // whatever state was bound before.
                if dxil_suppressed && !multi_target {
                    // Attribute the drop to a screen-class pending
                    // bind when this list's suppression came from one
                    // (and that pipeline is still deferred on this
                    // device): a one-time screen pass lost here is
                    // the loud `[PHOENIX-SCREEN-DRAW]` case, counted
                    // in addition to the generic suppressed-draw
                    // trace below. The pipeline stays queued for its
                    // next bind (see the bind drop above); this draw
                    // itself cannot be recorded against a phantom
                    // pipeline.
                    let pending_screen = dxil_pending_screen(a.rcx).filter(|&pipeline| {
                        o.0.get(&pipeline).is_some_and(|p| {
                            p.kind == Kind::DxilPipeline && p.parent == Some(device)
                        })
                    });
                    match pending_screen {
                        Some(pipeline) => dxil_screen_draw_count(
                            &DXIL_SCREEN_DRAWS_DROPPED,
                            "draw-pending-drop",
                            a.rcx,
                            pipeline,
                            "screen pipeline pending-compile; pipeline queued for next bind",
                        ),
                        None => dxil_clear_pending_screen(a.rcx),
                    }
                }
                dxil_drop_trace(&DXIL_DRAW_DROPS, |total| {
                    format!(
                        "[PHOENIX-LIST-DRAW-DROP] list={:#x} pipeline_suppressed={dxil_suppressed} target_suppressed={multi_target} total={total}",
                        a.rcx
                    )
                });
                return Ok(0);
            }
            if strip_topology {
                dxil_strip_draw_recorded(
                    a.rcx,
                    false,
                    u32::try_from(a.rdx).unwrap_or(u32::MAX),
                );
            }
            let mut g = state.graphics.lock().unwrap();
            if dxil_mode {
                if a.rdx != 3 || a.r8 != 1 || a.r9 != 0 || start_instance != 0 {
                    return Err(FAULT);
                }
                g.record_provisioned_dxil(list_handle, C::DrawProvisionedDxilTriangle)
                    .map_err(|_| FAULT)?;
            } else {
                g.cmd_draw_instanced(
                    list_handle,
                    a.rdx as u32,
                    a.r8 as u32,
                    a.r9 as u32,
                    start_instance as u32,
                )
                .map_err(|_| FAULT)?;
            }
            if rect_topology {
                dxil_rect_count(&DXIL_RECT_DRAWS_RECORDED, "draw-recorded", a.rcx);
            }
            Ok(0)
        }
        _ => Err(FAULT),
    }
}

#[cfg(test)]
mod rect_topology_diagnostic_tests {
    use super::*;

    #[test]
    fn rect_topology_map_tracks_latest_topology_per_list() {
        // Unique guest-address-shaped keys so the shared diagnostic map
        // cannot collide with another test's list object.
        const RECT_LIST: u64 = 0xf000_0001;
        const TRIANGLE_LIST: u64 = 0xf000_0002;
        dxil_rect_note_topology(RECT_LIST, 17);
        dxil_rect_note_topology(TRIANGLE_LIST, 4);
        assert!(dxil_list_is_rect_topology(RECT_LIST));
        assert!(!dxil_list_is_rect_topology(TRIANGLE_LIST));
        assert!(!dxil_list_is_rect_topology(0xf000_0003));
        dxil_rect_note_topology(RECT_LIST, 4);
        assert!(!dxil_list_is_rect_topology(RECT_LIST));
    }

    /// Console topology 5 is the triangle strip: it is recorded per list
    /// so the draw paths can count strip draws, and any other topology
    /// clears the mark.
    #[test]
    fn strip_topology_map_tracks_latest_topology_per_list() {
        const STRIP_LIST: u64 = 0xf000_0011;
        const LIST_LIST: u64 = 0xf000_0012;
        dxil_note_strip_topology(STRIP_LIST, 5);
        dxil_note_strip_topology(LIST_LIST, 4);
        assert!(dxil_list_is_strip_topology(STRIP_LIST));
        assert!(!dxil_list_is_strip_topology(LIST_LIST));
        assert!(!dxil_list_is_strip_topology(0xf000_0013));
        dxil_note_strip_topology(STRIP_LIST, 17);
        assert!(!dxil_list_is_strip_topology(STRIP_LIST));
    }

    /// Hand-derived triangle-strip expansion: successive triangles
    /// share an edge and alternate winding, giving
    /// `(0,1,2), (2,1,3), (2,3,4), (4,3,5), ...`. Fewer than three
    /// vertices form no triangle, and there is no restart: every
    /// consecutive triple contributes, so a repeated guest vertex
    /// yields degenerate seam triangles rather than a new strip.
    #[test]
    fn strip_triangle_positions_expand_with_alternate_winding() {
        // The canonical expansion lives in the graphics module
        // (`crate::graphics::triangle_strip_positions`); the V44
        // staging expansion uses the same definition.
        let collect =
            |count: u32| crate::graphics::triangle_strip_positions(count).collect::<Vec<_>>();
        assert_eq!(collect(0), Vec::<[u32; 3]>::new());
        assert_eq!(collect(1), Vec::<[u32; 3]>::new());
        assert_eq!(collect(2), Vec::<[u32; 3]>::new());
        assert_eq!(collect(3), vec![[0, 1, 2]]);
        assert_eq!(collect(4), vec![[0, 1, 2], [2, 1, 3]]);
        assert_eq!(collect(5), vec![[0, 1, 2], [2, 1, 3], [2, 3, 4]]);
        assert_eq!(
            collect(7),
            vec![[0, 1, 2], [2, 1, 3], [2, 3, 4], [4, 3, 5], [4, 5, 6]]
        );
        // The length is `count - 2` (saturating), as the recorded-draw
        // log reports it. The iterator is lazy: the first triangles
        // of an absurd count are still O(1).
        let mut first = crate::graphics::triangle_strip_positions(u32::MAX);
        assert_eq!(first.next(), Some([0, 1, 2]));
        assert_eq!(first.next(), Some([2, 1, 3]));
        for count in [0u32, 1, 2, 3, 4, 9] {
            assert_eq!(
                crate::graphics::triangle_strip_positions(count).count(),
                count.saturating_sub(2) as usize,
                "count={count}"
            );
        }
    }

}

#[cfg(test)]
mod bind_wait_budget_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn lasting_pipelines_always_keep_the_long_wait() {
        // Compute/bake class: never tightened, at any ordinal, present
        // count, or waiter burst.
        assert_eq!(
            dxil_bind_wait_budget(1, 0, 1, true, false, true, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(100_000, 100_000, 999, true, false, true, true),
            DXIL_BIND_WAIT_LONG
        );
    }

    #[test]
    fn shared_wait_allowance_parses_and_refills_per_present() {
        assert_eq!(
            dxil_bind_wait_allowance_from(None),
            Duration::from_millis(DXIL_BIND_WAIT_ALLOWANCE_DEFAULT_MS)
        );
        assert_eq!(
            dxil_bind_wait_allowance_from(Some("250")),
            Duration::from_millis(250)
        );
        assert_eq!(dxil_bind_wait_allowance_from(Some("0")), Duration::ZERO);
        assert_eq!(
            dxil_bind_wait_allowance_from(Some("not-a-number")),
            Duration::from_millis(DXIL_BIND_WAIT_ALLOWANCE_DEFAULT_MS)
        );
        // Every bind in one present shares the window; a new present refills.
        let allowance = Duration::from_millis(100);
        let now = std::time::Instant::now();
        let mut window = DxilBindWaitAllowance {
            presents: None,
            started: None,
            spent: Duration::ZERO,
        };
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(&mut window, 7, allowance, now),
            allowance
        );
        dxil_bind_wait_allowance_spend_in(&mut window, 7, Duration::from_millis(60), now);
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(&mut window, 7, allowance, now),
            Duration::from_millis(40)
        );
        dxil_bind_wait_allowance_spend_in(&mut window, 7, Duration::from_millis(90), now);
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(&mut window, 7, allowance, now),
            Duration::ZERO
        );
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(&mut window, 8, allowance, now),
            allowance
        );
        // A stalled present counter cannot refuse binds forever: the same
        // window refills once its scheduler window has elapsed.
        dxil_bind_wait_allowance_spend_in(&mut window, 8, allowance, now);
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(&mut window, 8, allowance, now),
            Duration::ZERO
        );
        assert_eq!(
            dxil_bind_wait_allowance_remaining_in(
                &mut window,
                8,
                allowance,
                now + DXIL_BIND_WAIT_ALLOWANCE_WINDOW
            ),
            allowance
        );
    }

    /// One locked take reserves the pause it hands out: a second waiter in
    /// the same window sees only what the first left, never the same
    /// remainder again. The former read-then-spend pair (two locked calls)
    /// let both waiters observe the full remainder and both sleep it, so
    /// the shared cap bounded each wait but not their sum.
    #[test]
    fn shared_allowance_take_reserves_the_pause_before_the_next_waiter() {
        let allowance = Duration::from_millis(100);
        let now = std::time::Instant::now();
        let mut window = DxilBindWaitAllowance {
            presents: None,
            started: None,
            spent: Duration::ZERO,
        };
        assert_eq!(
            dxil_bind_wait_allowance_take_in(
                &mut window,
                3,
                allowance,
                Duration::from_millis(80),
                now
            ),
            Some(Duration::from_millis(80))
        );
        assert_eq!(
            dxil_bind_wait_allowance_take_in(
                &mut window,
                3,
                allowance,
                Duration::from_millis(80),
                now
            ),
            Some(Duration::from_millis(20)),
            "the second waiter gets the remainder the first did not reserve"
        );
        assert_eq!(
            dxil_bind_wait_allowance_take_in(
                &mut window,
                3,
                allowance,
                Duration::from_millis(80),
                now
            ),
            None,
            "a spent window refuses instead of sleeping again"
        );
        // A new present refills the window, and a take never exceeds the
        // caller's request.
        assert_eq!(
            dxil_bind_wait_allowance_take_in(
                &mut window,
                4,
                allowance,
                Duration::from_millis(80),
                now
            ),
            Some(Duration::from_millis(80))
        );
        assert_eq!(
            dxil_bind_wait_allowance_take_in(
                &mut window,
                4,
                allowance,
                Duration::from_millis(1),
                now
            ),
            Some(Duration::from_millis(1))
        );
    }

    #[test]
    fn screen_pipelines_always_keep_the_long_wait() {
        // Screen/fullscreen class: like lasting, never
        // burst-tightened -- the long wait holds at any ordinal,
        // present count, or waiter burst, quiet or bursting.
        assert_eq!(
            dxil_bind_wait_budget(1, 0, 1, false, true, true, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(301, 300, 9, false, true, true, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(100_000, 100_000, 999, false, true, true, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(100_000, 100_000, 999, true, true, true, true),
            DXIL_BIND_WAIT_LONG
        );
    }

    #[test]
    fn startup_grace_keeps_the_long_wait_for_ordinary_binds() {
        // First 300 waits with fewer than 300 presents: grace, even in
        // a waiter burst (tightening is a post-grace policy).
        assert_eq!(
            dxil_bind_wait_budget(1, 0, 1, false, false, false, false),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(300, 299, 99, false, false, false, false),
            DXIL_BIND_WAIT_LONG
        );
    }

    #[test]
    fn grace_ends_on_either_signal_and_then_quiet_or_burst_applies() {
        // Bind-count bound passed (presents still 0, no unpresented
        // burst): tightened.
        assert_eq!(
            dxil_bind_wait_budget(301, 0, 8, false, false, false, false),
            Duration::from_millis(25)
        );
        assert_eq!(
            dxil_bind_wait_budget(301, 0, 9, false, false, false, false),
            Duration::from_millis(10)
        );
        // Present-count bound reached first (few deferred binds, no
        // burst): tightened the same way -- the old 300-present cliff
        // now applies only without a still-unpresented burst (next test).
        assert_eq!(
            dxil_bind_wait_budget(1, 300, 8, false, false, false, false),
            Duration::from_millis(25)
        );
        assert_eq!(
            dxil_bind_wait_budget(1, 300, 9, false, false, false, false),
            Duration::from_millis(10)
        );
        // Boundary: exactly 8 concurrent waiters is quiet, not burst.
        assert_eq!(
            dxil_bind_wait_budget(10_000, 10_000, 8, false, false, false, false),
            Duration::from_millis(25)
        );
    }

    #[test]
    fn burst_grace_survives_the_present_cliff_until_a_large_frame_or_the_caps() {
        // Past both legacy bounds (300 binds / 300 presents) with a
        // creation burst still unpresented and no large frame yet:
        // the long wait holds -- the 300-present cliff no longer
        // ends grace mid-burst, even in a waiter burst.
        assert_eq!(
            dxil_bind_wait_budget(301, 300, 99, false, false, false, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(1, 301, 99, false, false, false, true),
            DXIL_BIND_WAIT_LONG
        );
        // At the absolute caps the burst grace still holds; one past
        // either cap it ends (no infinite wait), quiet/burst applies.
        assert_eq!(
            dxil_bind_wait_budget(3000, 3000, 9, false, false, false, true),
            DXIL_BIND_WAIT_LONG
        );
        assert_eq!(
            dxil_bind_wait_budget(3001, 3000, 8, false, false, false, true),
            Duration::from_millis(25)
        );
        assert_eq!(
            dxil_bind_wait_budget(3000, 3001, 9, false, false, false, true),
            Duration::from_millis(10)
        );
        // First large frame observed: grace ends at once, legacy and
        // extended alike, even at low legacy counts with a burst live.
        assert_eq!(
            dxil_bind_wait_budget(1, 1, 8, false, false, true, true),
            Duration::from_millis(25)
        );
        assert_eq!(
            dxil_bind_wait_budget(301, 300, 9, false, false, true, true),
            Duration::from_millis(10)
        );
        assert_eq!(DXIL_BIND_WAIT_GRACE_ABS_BINDS, 3000);
        assert_eq!(DXIL_BIND_WAIT_GRACE_ABS_PRESENTS, 3000);
    }

    #[test]
    fn burst_tracker_keeps_grace_through_small_presents_and_ends_at_a_large_frame() {
        let mut tracker = DxilBurstGraceTracker::default();
        // Pre-present creation burst on the first observation.
        assert_eq!(tracker.observe(0, 0, 0), (false, false));
        assert_eq!(tracker.observe(0, 31, 0), (false, false));
        assert_eq!(tracker.observe(0, 32, 0), (false, true));
        // Many small presents, each still creating a burst chunk:
        // never large (2 draws/present), burst stays unpresented.
        let mut pipelines = 32u64;
        let mut draws = 0u64;
        for present in 1..=400u64 {
            pipelines += 100;
            draws += 2;
            assert_eq!(
                tracker.observe(present, pipelines, draws),
                (false, true),
                "present={present}"
            );
        }
        // One large present (300 finalized draws) ends grace; the
        // tracker keeps reporting it on later small presents. (No
        // new pipelines arrived at this observation, so the burst
        // excess over the new baseline is zero.)
        assert_eq!(tracker.observe(401, pipelines, draws + 300), (true, false));
        assert_eq!(tracker.current(), (true, false));
        // A steady trickle after a present is not a burst.
        let mut steady = DxilBurstGraceTracker::default();
        assert_eq!(steady.observe(10, 1000, 5000), (false, false));
        assert_eq!(steady.observe(11, 1001, 5002), (false, false));
        // Several presents between observations average out: 10 tiny
        // frames (10 draws total) are not large; one 300-draw frame
        // observed singly is.
        let mut averaged = DxilBurstGraceTracker::default();
        assert_eq!(averaged.observe(0, 0, 0), (false, false));
        assert_eq!(averaged.observe(10, 0, 10), (false, false));
        assert_eq!(averaged.observe(11, 0, 310), (true, false));
        // Counter regression (new context) rebaselines and clears
        // the large-frame verdict.
        assert_eq!(averaged.observe(0, 5, 0), (false, false));
    }

    #[test]
    fn pending_expiry_drops_per_draw_terminal_refusals_suppress_the_list() {
        use Slot86RetryOutcome as O;
        // Wait expired still pending-compile (in flight) or still
        // waiting for retry admission: per-draw only.
        assert!(dxil_bind_drop_is_per_draw_pending(
            &O::RefusedRecent,
            true,
            false
        ));
        assert!(dxil_bind_drop_is_per_draw_pending(
            &O::BudgetExhausted,
            false,
            false
        ));
        assert!(dxil_bind_drop_is_per_draw_pending(
            &O::BudgetExhausted,
            true,
            true
        ));
        // Screen binds return these only at their long-wait deadline
        // (guard/failed outcomes are waited out): pending expiry.
        assert!(dxil_bind_drop_is_per_draw_pending(
            &O::RefusedRecent,
            false,
            true
        ));
        assert!(dxil_bind_drop_is_per_draw_pending(
            &O::Failed("refused".into()),
            false,
            true
        ));
        // Timestamp guard with nothing in flight and an ordinary
        // failed compile: terminal for this attempt, whole-list.
        assert!(!dxil_bind_drop_is_per_draw_pending(
            &O::RefusedRecent,
            false,
            false
        ));
        assert!(!dxil_bind_drop_is_per_draw_pending(
            &O::Failed("refused".into()),
            true,
            false
        ));
        // Permanent refusal and promotion are never per-draw pending
        // drops, even with a claim reading in flight / screen class.
        assert!(!dxil_bind_drop_is_per_draw_pending(
            &O::RefusedPermanent("nope".into()),
            true,
            true
        ));
        assert!(!dxil_bind_drop_is_per_draw_pending(
            &O::Promoted(GraphicsHandle::NULL),
            true,
            true
        ));
    }

    #[test]
    fn pending_drop_map_tracks_and_clears_per_list() {
        const LIST: u64 = 0xf000_0031;
        const PIPELINE: u64 = 0xf000_0032;
        dxil_clear_pending_drop(LIST);
        assert_eq!(dxil_pending_drop(LIST), None);
        dxil_note_pending_drop(LIST, PIPELINE);
        assert_eq!(dxil_pending_drop(LIST), Some(PIPELINE));
        // A later pending bind on the same list replaces the record;
        // a successful bind (or terminal refusal) clears it.
        dxil_note_pending_drop(LIST, PIPELINE + 1);
        assert_eq!(dxil_pending_drop(LIST), Some(PIPELINE + 1));
        dxil_clear_pending_drop(LIST);
        assert_eq!(dxil_pending_drop(LIST), None);
    }

    #[test]
    fn screen_binds_wait_out_guard_and_failed_compile_instead_of_dropping() {
        use DxilPendingRetry::*;
        // Screen class, before the long-wait deadline: neither the
        // timestamp guard after a failed prewarm (nothing in flight)
        // nor a failed inline compile drops the bind sight unseen --
        // the poll keeps waiting inside the screen long wait, where
        // the guard expiry turns the next attempt into a compile or
        // a promotion.
        assert!(dxil_retry_should_wait(true, RefusedRecent, false, false));
        assert!(dxil_retry_should_wait(true, Failed, false, false));
        assert!(dxil_retry_should_wait(true, RefusedRecent, true, false));
        assert!(dxil_retry_should_wait(true, BudgetExhausted, false, false));
        // At/past the deadline every screen pending outcome stops:
        // that bind drops loudly and re-queues for its next bind
        // (see `dxil_retry_deferred_waiting`), it does not wait on.
        assert!(!dxil_retry_should_wait(true, RefusedRecent, false, true));
        assert!(!dxil_retry_should_wait(true, Failed, false, true));
        assert!(!dxil_retry_should_wait(true, BudgetExhausted, false, true));
        assert!(!dxil_retry_should_wait(true, RefusedRecent, true, true));
    }

    #[test]
    fn ordinary_binds_keep_the_preexisting_drop_behavior() {
        use DxilPendingRetry::*;
        // Ordinary class is unchanged by the screen policy: the
        // timestamp guard with nothing in flight and a failed
        // inline compile still drop this bind immediately (the next
        // bind after the guard retries); only a genuinely in-flight
        // compile and a refilling budget wait.
        assert!(!dxil_retry_should_wait(false, RefusedRecent, false, false));
        assert!(!dxil_retry_should_wait(false, Failed, false, false));
        assert!(!dxil_retry_should_wait(false, Failed, true, false));
        assert!(dxil_retry_should_wait(false, RefusedRecent, true, false));
        assert!(dxil_retry_should_wait(false, BudgetExhausted, false, false));
        assert!(!dxil_retry_should_wait(false, RefusedRecent, true, true));
        assert!(!dxil_retry_should_wait(false, BudgetExhausted, false, true));
    }

    #[test]
    fn ordinary_same_present_repeats_skip_the_refilled_wait_only() {
        // Larp `SkipInFlight`: the first tightened wait spends its
        // budget; a repeat bind of the same pipeline at the same
        // present (or a regressed/contended read of it, `<=` as in
        // larp's `frame <= dropped_frame`) drops at once.
        assert!(dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_BURST,
            false,
            false,
            Some(42),
            42
        ));
        assert!(dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_QUIET,
            false,
            false,
            Some(42),
            0
        ));
        // The next present waits normally again; no recorded miss
        // never skips.
        assert!(!dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_BURST,
            false,
            false,
            Some(42),
            43
        ));
        assert!(!dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_BURST,
            false,
            false,
            None,
            42
        ));
        // Long-wait classes never skip, even tightened-shaped
        // inputs: lasting and screen always hold the long wait,
        // and a grace bind's budget is the long wait itself.
        assert!(!dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_LONG,
            false,
            false,
            Some(42),
            42
        ));
        assert!(!dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_BURST,
            true,
            false,
            Some(42),
            42
        ));
        assert!(!dxil_should_skip_inflight_wait(
            DXIL_BIND_WAIT_BURST,
            false,
            true,
            Some(42),
            42
        ));
    }

    #[test]
    fn inflight_miss_record_is_monotonic_and_bounded() {
        let key: Slot86DeferredRetryKey = (0, 0xf000_0021);
        let mut map = BTreeMap::new();
        dxil_note_inflight_miss_in(&mut map, key, 10);
        // Backwards recordings never move the miss backwards
        // (larp's monotonic `record_budget_miss`).
        dxil_note_inflight_miss_in(&mut map, key, 9);
        assert_eq!(map.get(&key), Some(&10));
        dxil_note_inflight_miss_in(&mut map, key, 11);
        assert_eq!(map.get(&key), Some(&11));
        // At the cap, a new key clears the map instead of growing
        // past it; later recordings repopulate it.
        let mut map = BTreeMap::new();
        for i in 0..DXIL_INFLIGHT_MISS_MAX as u64 {
            dxil_note_inflight_miss_in(&mut map, (0, i), i);
        }
        assert_eq!(map.len(), DXIL_INFLIGHT_MISS_MAX);
        dxil_note_inflight_miss_in(&mut map, (0, u64::MAX), 1);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&(0, u64::MAX)), Some(&1));
    }

    #[test]
    fn screen_window_is_shared_between_binds_not_refilled_per_bind() {
        use std::time::Instant;
        // Inter-present window: the first screen bind at a present
        // count establishes the shared end; a later bind in the same
        // inter-present interval gets only what is left of it, not a
        // fresh per-bind long wait.
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut window = None;
        // First bind: its own 10 s deadline binds (window is 15 s).
        assert_eq!(
            dxil_screen_wait_deadline(&mut window, 7, t, t + DXIL_BIND_WAIT_LONG),
            t + s(10)
        );
        // Second bind 14 s later, same present: 1 s of the shared
        // 15 s window left, not 10 s more.
        assert_eq!(
            dxil_screen_wait_deadline(&mut window, 7, t + s(14), t + s(24)),
            t + s(15)
        );
    }

    #[test]
    fn screen_window_expiry_keeps_the_past_end_until_the_next_present() {
        use std::time::Instant;
        // After the shared window ends, further binds at the same
        // present count get a deadline already in the past (the
        // caller still makes its first promotion/compile attempt,
        // then a pending outcome drops loudly); the next present
        // establishes a fresh window.
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut window = None;
        assert_eq!(
            dxil_screen_wait_deadline(&mut window, 7, t, t + DXIL_BIND_WAIT_LONG),
            t + s(10)
        );
        assert_eq!(
            dxil_screen_wait_deadline(&mut window, 7, t + s(40), t + s(50)),
            t + s(15)
        );
        // Next present, 40 s in: a fresh window, so this bind's own
        // 10 s deadline governs again.
        assert_eq!(
            dxil_screen_wait_deadline(&mut window, 8, t + s(40), t + s(50)),
            t + s(50)
        );
        assert_eq!(DXIL_SCREEN_WAIT_WINDOW, s(15));
    }

    #[test]
    fn pending_screen_map_tracks_and_clears_per_list() {
        const LIST: u64 = 0xf000_0011;
        const PIPELINE: u64 = 0xf000_0012;
        dxil_clear_pending_screen(LIST);
        assert_eq!(dxil_pending_screen(LIST), None);
        dxil_note_pending_screen(LIST, PIPELINE);
        assert_eq!(dxil_pending_screen(LIST), Some(PIPELINE));
        // A later pending screen bind on the same list replaces the
        // record; a successful bind clears it.
        dxil_note_pending_screen(LIST, PIPELINE + 1);
        assert_eq!(dxil_pending_screen(LIST), Some(PIPELINE + 1));
        dxil_clear_pending_screen(LIST);
        assert_eq!(dxil_pending_screen(LIST), None);
    }
}
// An archive is a source of parser hints only. Never construct a PSO
// from proximity in a file, or substitute archive bytes for guest bytes.
const SHADER_WINDOW: usize = 1 << 20;
const SHADER_INDEX_LIMIT: usize = 8192;
type ShaderLocations = BTreeMap<[u8; 32], u64>;

fn merge_shader_locations(index: &mut ShaderLocations, local: ShaderLocations) {
    for (digest, offset) in local {
        index.entry(digest).and_modify(|at| *at = (*at).min(offset)).or_insert(offset);
    }
}

/// Retain one block of lookahead: even a maximum-size container starting
/// at the last byte fits. Each start belongs to exactly one block.
fn discover_shader_containers(
    mut input: impl std::io::Read,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> std::io::Result<ShaderLocations> {
    let mut data = vec![0; SHADER_WINDOW * 2];
    let mut filled = 0;
    let mut base = 0u64;
    let mut index = ShaderLocations::new();
    loop {
        while filled < data.len() {
            let end = (filled + SHADER_WINDOW).min(data.len());
            match input.read(&mut data[filled..end]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let mut local = ShaderLocations::new();
        let bytes = &data[..filled];
        // Bound repeated validation/hashing of adversarial overlapping spans.
        let mut budget = SHADER_WINDOW * 4;
        for (start, header) in bytes.windows(32).take(SHADER_WINDOW).enumerate() {
            if !header.starts_with(b"DXBC") {
                continue;
            }
            let size = read32(header, 24) as usize;
            if !(44..=SHADER_WINDOW).contains(&size) || size > filled - start {
                continue;
            }
            budget = budget.checked_sub(size).ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::InvalidData, "excess overlapping shader candidates"
            ))?;
            let blob = &bytes[start..start + size];
            if crate::cci::DxbcContainer::parse(blob).is_err() {
                continue;
            }
            let digest = slot86_blake3(blob);
            if !local.contains_key(&digest) && (index.contains_key(&digest) || visit(blob)) {
                local.insert(digest, base + start as u64);
                if index.len() + local.len() >= SHADER_INDEX_LIMIT {
                    merge_shader_locations(&mut index, local);
                    if index.len() >= SHADER_INDEX_LIMIT {
                        return Ok(index);
                    }
                    local = ShaderLocations::new();
                }
            }
        }
        merge_shader_locations(&mut index, local);
        if filled <= SHADER_WINDOW {
            return Ok(index);
        }
        data.copy_within(SHADER_WINDOW..filled, 0);
        filled -= SHADER_WINDOW;
        base += SHADER_WINDOW as u64;
    }
}

/// Locate diagnostic shader markers in one traversal. A window owns
/// marker starts and borrows three trailing bytes from the next window.
fn shader_marker_offsets(bytes: &[u8]) -> [Vec<usize>; 3] {
    const WINDOW: usize = 1 << 20;
    let mut offsets = [Vec::new(), Vec::new(), Vec::new()];
    for start in (0..bytes.len()).step_by(WINDOW) {
        let tail = &bytes[start..];
        for (i, word) in tail[..tail.len().min(WINDOW + 3)].windows(4).enumerate() {
            let bucket = match word {
                b"BC\xc0\xde" => 0,
                b"DXIL" => 1,
                b"DXBC" => 2,
                _ => continue,
            };
            offsets[bucket].push(start + i);
        }
    }
    offsets
}

#[test]
fn shader_markers_cross_windows_once() {
    let mut bytes = vec![0; (1 << 20) - 2];
    let start = bytes.len();
    bytes.extend_from_slice(b"DXBC\xc0\xdeDXILDXB");
    assert_eq!(
        shader_marker_offsets(&bytes),
        [vec![start + 2], vec![start + 6], vec![start]]
    );
}
