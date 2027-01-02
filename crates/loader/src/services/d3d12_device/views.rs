// A single-level RGBA16F volume has eight logical bytes per texel.
// This validates metadata only; the console's tiled footprint is unknown.
fn volume_payload(raw: &[u8; 56]) -> Option<u64> {
    let width = read64(raw, 16);
    let height = u64::from(read32(raw, 24));
    let depth = u64::from(read16(raw, 28));
    if read32(raw, 0) != 4
        || read64(raw, 8) != 0
        || ![width, height, depth].iter().all(|v| (1..=2048).contains(v))
        || read16(raw, 30) != 1
        || read32(raw, 32) != 10
        || read32(raw, 36) != 1
        || read32(raw, 40) != 0
        || read32(raw, 44) != 0x105
        || !(read32(raw, 48) == 0x300000
            || (read32(raw, 48) == 0x300004
                && matches!([width, height, depth], [33, 33, 33] | [64, 64, 64])))
    {
        return None;
    }
    Some(width * height * depth * 8)
}

fn volume_srv_payload(raw: &[u8; 56], view: &[u8; 48]) -> Option<u64> {
    if read32(view, 0) != 10
        || read32(view, 4) != 8
        || read32(view, 8) != 5768
        || read32(view, 16) != 0
        || read32(view, 20) != 1
        || view[24..40] != [0; 16]
        || read64(view, 40) == 0
        || read64(view, 40) % 4096 != 0
    {
        return None;
    }
    volume_payload(raw)
}

// Placed UAVs have no component mapping. The union starts at byte 8;
// the extended GPU address follows at byte 40, as for placed SRVs.
fn volume_uav_range(raw: &[u8; 56], view: &[u8; 48]) -> Option<(u16, u16)> {
    volume_payload(raw)?;
    if read32(raw, 48) != 0x300004
        || !matches!(read32(view, 0), 0 | 10)
        || read32(view, 4) != 8
        || read32(view, 8) != 0
        || view[20..40] != [0; 20]
        || read64(view, 40) == 0
        || read64(view, 40) % 4096 != 0
    {
        return None;
    }
    let first = read32(view, 12);
    let remaining = u32::from(read16(raw, 28)).checked_sub(first)?;
    let count = match read32(view, 16) {
        u32::MAX => remaining,
        n => n,
    };
    (count != 0 && count <= remaining).then_some((first as u16, count as u16))
}

fn placed_r32f_1d_view(
    o: &Objects,
    state: &ServicesState,
    m: &GuestMemory,
    a: &Win64Args,
    dest: u64,
    writable: bool,
) -> Result<(), &'static str> {
    let device = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device).ok_or("invalid device")?;
    let obj = o.0.get(&a.rdx).filter(|r| r.kind == Kind::Resource).ok_or("invalid texture")?;
    let info = obj.resource.as_ref().ok_or("missing texture metadata")?;
    if obj.cxxviii_placed_desc.is_none() || info.device_ptr != a.rcx || info.format != 41
        || info.dimension != ResourceDimension::Texture1D || info.bytes != 65536
        || info.flags != 0x300004
    {
        return Err("inconsistent R32F texture");
    }
    let mut g = state.graphics.lock().map_err(|_| "graphics lock unavailable")?;
    let base = g.effective_guest_backing_addr(obj.handle).ok_or("missing texture backing")?;
    if (!m.cxxviii_is_physical_span(base, 65536) && m.clxxvii_sparse_backing(base, 65536).is_none())
        || !m.can_read(base, info.bytes) || (writable && !m.can_write(base, info.bytes))
    {
        return Err("invalid R32F texture backing");
    }
    g.record_r32f_1d_view(device.handle, obj.handle, writable, CpuDescriptorHandle(dest))
        .map_err(|_| "R32F Texture1D view rejected")
}

// Object-backed views carry no trailing GPU address. Resolve the address
// from the live placement, retaining the full padded footprint check.
fn placed_volume_view(
    o: &Objects,
    state: &ServicesState,
    m: &GuestMemory,
    a: &Win64Args,
    dest: u64,
    format: u32,
    uav: Option<&[u32; 9]>,
) -> Result<(), &'static str> {
    let device = o.0.get(&a.rcx).filter(|d| d.kind == Kind::Device).ok_or("invalid device")?;
    let obj = o.0.get(&a.rdx).filter(|r| r.kind == Kind::Resource).ok_or("invalid volume")?;
    let info = obj.resource.as_ref().ok_or("missing volume metadata")?;
    let placed = obj.cxxviii_placed_desc.as_ref().ok_or("missing volume placement")?;
    let raw: &[u8; 56] = placed[..56].try_into().unwrap();
    let (size, _) = tiled_volume_allocation(raw).ok_or("invalid volume allocation")?;
    if info.device_ptr != a.rcx || info.dimension != ResourceDimension::Texture3D
        || info.bytes as u64 != size || info.flags != 0x300004 || info.format != read32(raw, 32)
        || (format != info.format && !(uav.is_some() && format == 0))
    {
        return Err("foreign or inconsistent volume");
    }
    let mut g = state.graphics.lock().map_err(|_| "graphics lock unavailable")?;
    let base = g.effective_guest_backing_addr(obj.handle).ok_or("missing volume address")?;
    if !m.cxxviii_is_physical_span(base, size) && m.clxxvii_sparse_backing(base, size).is_none() {
        return Err("volume no longer backed");
    }
    let dest = CpuDescriptorHandle(dest);
    if crate::graphics::tiled_view_block(info.format).is_some() {
        m.validate_access(base, size as usize, "read").map_err(|_| "unreadable tiled volume")?;
        let slices = if let Some(words) = uav {
            if words[2] != 0 || !m.can_write(base, size as usize) {
                return Err("invalid tiled volume UAV");
            }
            let first = u16::try_from(words[3]).map_err(|_| "invalid first slice")?;
            let remaining = read16(raw, 28).checked_sub(first).ok_or("invalid first slice")?;
            let count = if words[4] == u32::MAX { remaining } else {
                u16::try_from(words[4]).map_err(|_| "invalid slice count")?
            };
            Some((first, count))
        } else {
            None
        };
        return g.record_tiled_volume_view(device.handle, obj.handle, slices, dest)
            .map_err(|_| "tiled volume view rejected");
    }
    let payload = volume_payload(raw).ok_or("invalid volume payload")?;
    if let Some(words) = uav {
        let mut view = [0u8; 48];
        for (word, dst) in words[..5].iter().zip(view.chunks_exact_mut(4)) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        view[40..].copy_from_slice(&base.to_le_bytes());
        let (first, count) = volume_uav_range(raw, &view).ok_or("invalid volume slice range")?;
        g.record_lut_uav(device.handle, m, base, read16(raw, 28), first, count, dest)
            .map_err(|_| "volume UAV rejected")
    } else {
        g.phoenix_v9_create_typed_texture_srv(
            device.handle, m, base, payload, info.width as u32, info.height,
            read16(raw, 28), info.format, 4, dest,
        ).map_err(|_| "volume SRV rejected")
    }
}

fn create_raw_volume_uav(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    if !super::xg_linear_computer::experimental_xg_enabled() || a.rdx == 0 || a.r8 == 0 {
        return Err(FAULT);
    }
    let mut raw = [0; 56];
    let mut view = [0; 48];
    m.read_bytes(a.rdx, &mut raw[..52]).map_err(ExitReason::MemoryFault)?;
    m.read_bytes(a.r8, &mut view).map_err(ExitReason::MemoryFault)?;
    let (first, count) = volume_uav_range(&raw, &view).ok_or_else(|| {
        eprintln!("[placed-uav] unsupported resource or view: resource_dim={} format={} view_dim={}",
            read32(&raw, 0), read32(&raw, 32), read32(&view, 4));
        FAULT
    })?;
    let o = objects.lock().map_err(|_| FAULT)?;
    let device = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device).ok_or(FAULT)?.handle;
    decode_uav_destination(&o, state, a.rcx, a.r9).map_err(|_| FAULT)?;
    state.graphics.lock().map_err(|_| FAULT)?.record_lut_uav(
        device, m, read64(&view, 40), read16(&raw, 28), first, count, CpuDescriptorHandle(a.r9),
    ).map_err(|error| {
        eprintln!("[placed-uav] rejected volume: {error:?}");
        FAULT
    })?;
    Ok(0)
}

#[test]
fn volume_lut_views_bound_w_slices_and_require_uav_flags() {
    let mut raw = [0; 56];
    for (offset, value) in [(0, 4u32), (16, 33), (24, 33), (28, 0x10021),
        (32, 10), (36, 1), (44, 0x105), (48, 0x300004)] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut view = [0; 48];
    for (offset, value) in [(0, 10u32), (4, 8), (8, 5768), (20, 1), (40, 4096)] {
        view[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(volume_srv_payload(&raw, &view), Some(287496));
    assert_eq!(volume_uav_range(&raw, &view), None);
    view[8..24].fill(0);
    view[16] = 33;
    assert_eq!(volume_uav_range(&raw, &view), Some((0, 33)));
    view[12] = 1;
    assert_eq!(volume_uav_range(&raw, &view), None);
    view[16..20].fill(255);
    assert_eq!(volume_uav_range(&raw, &view), Some((1, 32)));
    view[12] = 33;
    assert_eq!(volume_uav_range(&raw, &view), None);
    view[12] = 0;
    raw[48] = 0;
    assert_eq!(volume_uav_range(&raw, &view), None);
}

#[test]
fn volume_srv_counts_all_slices_and_rejects_extra_mips() {
    let mut raw = [0; 56];
    let mut view = [0; 48];
    for (offset, value) in [(0, 4u32), (16, 17), (24, 17), (28, 0x10011),
        (32, 10), (36, 1), (44, 0x105), (48, 0x300000)] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [(0, 10u32), (4, 8), (8, 5768), (20, 1), (40, 4096)] {
        view[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(volume_srv_payload(&raw, &view), Some(39304));
    view[20] = 2;
    assert_eq!(volume_srv_payload(&raw, &view), None);
    view[20] = 1;
    raw[28] = 0;
    assert_eq!(volume_srv_payload(&raw, &view), None);
}

fn structured_srv_extension_supported(extension: u32) -> bool {
    matches!(extension, 0 | 1 | 0x18 | 0x800100)
}

#[test]
fn structured_srv_extension_admits_observed_words_only() {
    for word in [0, 1, 0x18, 0x800100] {
        assert!(structured_srv_extension_supported(word));
    }
    for word in [2, 3, 0x17, 0x19, 0x800101, u32::MAX] {
        assert!(!structured_srv_extension_supported(word));
    }
}

/// Bound-check a descriptor window `[offset, offset + need)` against a heap
/// span of `capacity` bytes. On overread (including address wraparound) log
/// the requested and remaining bytes and return `true`; callers map that to
/// their existing error contract (`None`). In-bounds windows return `false`
/// and log nothing, so the successful path is unchanged.
fn descriptor_window_overread(
    heap: u64,
    slot: u64,
    offset: u64,
    need: u64,
    capacity: u64,
) -> bool {
    let available = capacity.saturating_sub(offset);
    let overread = offset.checked_add(need).is_none_or(|end| end > capacity);
    if overread {
        eprintln!(
            "[descriptor-window] heap={heap} slot={slot} requested={need}B available={available}B"
        );
    }
    overread
}

/// Last-hit resolution caches (D3D12 audit #1, interim).
///
/// Each cache holds a single entry, thread-local, storing only the
/// lookup key, the `Objects.0` map pointer the original scan chose, and
/// the identity fields needed to re-validate that choice. A hit
/// re-fetches the object with one BTreeMap `get` and re-checks every
/// field the scan matched on; any mismatch (object released, pointer
/// reused by a different object, base/backing/length mutated) falls
/// through to the original full scan, which stays authoritative.
/// There is no allocate/release path in this file to invalidate on
/// (allocation lives in the parent module), so validation by `get` is
/// what keeps a hit from ever returning a stale object. Only
/// successful resolutions are cached; misses and their diagnostics
/// re-run the scan every time. No auxiliary indexes are maintained
/// this round: a validated hit names a live object that still
/// satisfies the keyed query, and insertions of other objects are
/// picked up on the next key change or failed validation.
#[derive(Clone, Copy)]
struct RtvSlotCache {
    token: u64,
    heap_ptr: u64,
    base: u64,
    slots_len: usize,
}

#[derive(Clone, Copy)]
struct UploadBufferCache {
    device: u64,
    va: u64,
    size: usize,
    ptr: u64,
    handle: GraphicsHandle,
    upload: u64,
    bytes: usize,
}

#[derive(Clone, Copy)]
struct VertexBufferCache {
    device: u64,
    addr: u64,
    size: usize,
    ptr: u64,
    handle: GraphicsHandle,
    bytes: usize,
    upload: Option<u64>,
    placed: bool,
    guest_backing: Option<(u64, u64)>,
    backing: usize,
    kind: &'static str,
}

#[derive(Clone, Copy)]
struct ViewHeapSlotCache {
    device: u64,
    heap_ptr: u64,
    heap_handle: GraphicsHandle,
}

std::thread_local! {
    static RTV_SLOT_CACHE: std::cell::Cell<Option<RtvSlotCache>> =
        const { std::cell::Cell::new(None) };
    static UPLOAD_BUFFER_CACHE: std::cell::Cell<Option<UploadBufferCache>> =
        const { std::cell::Cell::new(None) };
    static VERTEX_BUFFER_CACHE: std::cell::Cell<Option<VertexBufferCache>> =
        const { std::cell::Cell::new(None) };
    static VIEW_HEAP_SLOT_CACHE: std::cell::Cell<Option<ViewHeapSlotCache>> =
        const { std::cell::Cell::new(None) };
}

fn rtv_slot_cache_probe(o: &Objects, token: u64) -> Option<(u64, usize)> {
    let entry = RTV_SLOT_CACHE.with(|cache| cache.get())?;
    if entry.token != token {
        return None;
    }
    let heap = o.0.get(&entry.heap_ptr)?.rtv.as_ref()?;
    if heap.base != entry.base || heap.slots.len() != entry.slots_len {
        return None;
    }
    let delta = token.checked_sub(heap.base)?;
    if delta % RTV_INCREMENT != 0 {
        return None;
    }
    let i = usize::try_from(delta / RTV_INCREMENT).ok()?;
    (i < heap.slots.len()).then_some((entry.heap_ptr, i))
}

fn rtv_slot_cache_store(entry: RtvSlotCache) {
    RTV_SLOT_CACHE.with(|cache| cache.set(Some(entry)));
}

fn resolve_upload_buffer_cache_probe(
    o: &Objects,
    device: u64,
    va: u64,
    size: usize,
) -> Option<(GraphicsHandle, usize)> {
    let entry = UPLOAD_BUFFER_CACHE.with(|cache| cache.get())?;
    if entry.device != device || entry.va != va || entry.size != size {
        return None;
    }
    let obj = o.0.get(&entry.ptr)?;
    if obj.handle != entry.handle {
        return None;
    }
    let info = obj.resource.as_ref()?;
    if info.device_ptr != device
        || info.dimension != ResourceDimension::Buffer
        || info.upload != Some(entry.upload)
        || info.bytes != entry.bytes
    {
        return None;
    }
    let off = usize::try_from(va.checked_sub(entry.upload)?).ok()?;
    (off.checked_add(size).is_some_and(|end| end <= info.bytes)).then_some((entry.handle, off))
}

fn resolve_upload_buffer_cache_store(entry: UploadBufferCache) {
    UPLOAD_BUFFER_CACHE.with(|cache| cache.set(Some(entry)));
}

fn resolve_vertex_buffer_view_cache_probe(
    o: &Objects,
    device: u64,
    addr: u64,
    size: usize,
) -> Option<(GraphicsHandle, usize, &'static str)> {
    let entry = VERTEX_BUFFER_CACHE.with(|cache| cache.get())?;
    if entry.device != device || entry.addr != addr || entry.size != size {
        return None;
    }
    let obj = o.0.get(&entry.ptr)?;
    if obj.handle != entry.handle {
        return None;
    }
    let info = obj.resource.as_ref()?;
    if info.device_ptr != device
        || info.dimension != ResourceDimension::Buffer
        || info.bytes != entry.bytes
        || info.upload != entry.upload
        || obj.cxxviii_placed_desc.is_some() != entry.placed
    {
        return None;
    }
    let (base, span, kind) = if entry.backing == 0 {
        (
            entry.upload?,
            info.bytes,
            if entry.placed { "placed" } else { "upload" },
        )
    } else if entry.backing == 1 {
        let (base, bytes) = obj.clxvi_backing?;
        if Some((base, bytes)) != entry.guest_backing {
            return None;
        }
        // Mirror the scan: intersect the aligned CLXVI span with the
        // resource length so padding past the resource is excluded.
        let span = usize::try_from(bytes.min(info.bytes as u64)).unwrap_or(usize::MAX);
        (base, span, "guest_backing")
    } else {
        return None;
    };
    if kind != entry.kind {
        return None;
    }
    let offset = usize::try_from(addr.checked_sub(base)?).ok()?;
    let end = offset.checked_add(size)?;
    (end <= span).then_some((entry.handle, offset, kind))
}

fn resolve_vertex_buffer_view_cache_store(entry: VertexBufferCache) {
    VERTEX_BUFFER_CACHE.with(|cache| cache.set(Some(entry)));
}

fn decode_view_heap_slot_cache_probe(
    o: &Objects,
    device: u64,
    handle: GraphicsHandle,
    index: u32,
) -> Option<(GraphicsHandle, u32)> {
    let entry = VIEW_HEAP_SLOT_CACHE.with(|cache| cache.get())?;
    // Only the heap owner is cached. The caller supplies a freshly decoded
    // and bounds-checked slot, which can differ on every descriptor write.
    if entry.device != device || entry.heap_handle != handle {
        return None;
    }
    let obj = o.0.get(&entry.heap_ptr)?;
    (obj.kind == Kind::ViewHeap && obj.parent == Some(device) && obj.handle == handle)
        .then_some((handle, index))
}

fn decode_view_heap_slot_cache_store(entry: ViewHeapSlotCache) {
    VIEW_HEAP_SLOT_CACHE.with(|cache| cache.set(Some(entry)));
}

fn rtv_slot(o: &Objects, token: u64) -> Option<(u64, usize)> {
    if let Some(hit) = rtv_slot_cache_probe(o, token) {
        return Some(hit);
    }
    let found = o.0.iter().find_map(|(&ptr, obj)| {
        let heap = obj.rtv.as_ref()?;
        let delta = token.checked_sub(heap.base)?;
        if delta % RTV_INCREMENT != 0 {
            return None;
        }
        let i = usize::try_from(delta / RTV_INCREMENT).ok()?;
        (i < heap.slots.len()).then_some((ptr, i, heap.base, heap.slots.len()))
    });
    if let Some((ptr, i, base, slots_len)) = found {
        rtv_slot_cache_store(RtvSlotCache {
            token,
            heap_ptr: ptr,
            base,
            slots_len,
        });
        return Some((ptr, i));
    }
    // No heap matched. If the token is increment-aligned past the end of the
    // nearest preceding heap, name that heap in a descriptor-window
    // diagnostic instead of failing silently. The `None` contract is
    // preserved; only the closest preceding heap is reported so a token
    // handled by a later heap never blames an earlier one.
    let mut nearest: Option<(u64, u64, u64, usize)> = None;
    for (&ptr, obj) in &o.0 {
        let Some(heap) = obj.rtv.as_ref() else {
            continue;
        };
        let Some(delta) = token.checked_sub(heap.base) else {
            continue;
        };
        if delta % RTV_INCREMENT != 0 {
            continue;
        }
        if delta / RTV_INCREMENT < heap.slots.len() as u64 {
            continue;
        }
        if nearest.is_none_or(|(base, _, _, _)| heap.base > base) {
            nearest = Some((heap.base, ptr, delta, heap.slots.len()));
        }
    }
    if let Some((_, ptr, delta, len)) = nearest {
        let slot = delta / RTV_INCREMENT;
        // `slots.len()` is allocation-bounded; fall back to unbounded on the
        // (unreachable) overflow rather than wrapping the span end.
        let capacity = (len as u64).checked_mul(RTV_INCREMENT).unwrap_or(u64::MAX);
        let _ = descriptor_window_overread(ptr, slot, delta, RTV_INCREMENT, capacity);
    }
    None
}
/// Formats this compatibility layer can name in a render-target or depth
/// view description. The list mirrors the resource formats `new_resource`
/// admits plus the two sampled formats the renderer already handles.
fn known_view_format(format: u32) -> bool {
    matches!(format, 0 | 40 | 45 | 91) || TextureFormat::from_dxgi(format).is_some()
}

/// The typed identity of one guest texture format on the typed-metadata SRV
/// path (PHOENIX_NATIVE_BATCH_V9).
///
/// `Named` is the `TextureFormat` variant the table in
/// `graphics/handles.rs` assigns to this DXGI code, so element and level
/// sizes are table facts rather than guesses. `Unnamed` is a format the
/// guest used but the table cannot name: no typed descriptor recorded for it
/// could ever be sampled, so the view is refused with this name instead of
/// installing an unexecutable descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedSrvFormat {
    Named(TextureFormat),
    Unnamed(&'static str),
}

fn typed_srv_format(format: u32) -> TypedSrvFormat {
    match TextureFormat::from_dxgi(format) {
        Some(named) => TypedSrvFormat::Named(named),
        None => TypedSrvFormat::Unnamed(guest_format_name(format)),
    }
}

/// DXGI names for the format codes this file's admissions mention by
/// number. Only names already stated elsewhere in the repository are
/// listed; an unlisted code is reported as `unnamed` rather than guessed.
fn guest_format_name(format: u32) -> &'static str {
    match format {
        28 => "R8G8B8A8_UNORM",
        29 => "R8G8B8A8_UNORM_SRGB",
        30 => "R8G8B8A8_UINT",
        41 => "R32_FLOAT",
        42 => "R32_UINT",
        43 => "R32_SINT",
        61 => "R8_UNORM",
        65 => "A8_UNORM",
        87 => "B8G8R8A8_UNORM",
        91 => "B8G8R8A8_UNORM_SRGB",
        _ => "unnamed",
    }
}

/// Routing of the sampled-texture SRV format word (PHOENIX_NATIVE_BATCH_V9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextureSrvRoute {
    /// The existing borrowed-texture path executes this format.
    Executable(TextureFormat),
    /// Exact typed identity as descriptor metadata only: the sampler path
    /// for this format is not implemented, so the descriptor records the
    /// format and span without claiming execution.
    TypedMetadata(TextureFormat),
    /// No `TextureFormat` variant exists; refuse by name rather than record
    /// a descriptor that can never be sampled.
    Refused(&'static str),
}

fn texture_srv_route(format: u32, volume: bool) -> Option<TextureSrvRoute> {
    match format {
        2 | 56 if !volume => TextureFormat::from_dxgi(format).map(TextureSrvRoute::TypedMetadata),
        28 if volume => Some(TextureSrvRoute::TypedMetadata(TextureFormat::Rgba8Unorm)),
        61 => Some(TextureSrvRoute::Executable(TextureFormat::R8Unorm)),
        65 => Some(TextureSrvRoute::Executable(TextureFormat::A8Unorm)),
        28 => Some(TextureSrvRoute::Executable(TextureFormat::Rgba8Unorm)),
        // The observed typed formats are decided by the TextureFormat
        // table, not by a second hand-written list: a named format keeps
        // exact typed metadata, an unnamed one is refused by name.
        29 | 30 | 41 | 42 | 43 | 87 | 91 => Some(match typed_srv_format(format) {
            TypedSrvFormat::Named(named) => TextureSrvRoute::TypedMetadata(named),
            TypedSrvFormat::Unnamed(name) => TextureSrvRoute::Refused(name),
        }),
        _ => None,
    }
}

/// Byte span `(offset, length)` of `mip_count` levels starting at
/// `first_mip` on a `width` x `height` surface of `format`, read from the
/// `TextureFormat` level table. Levels past 1x1 keep the 1x1 extent, as
/// `TextureFormat::level_extent` does; the shift domain is bounded so a
/// guest-supplied mip number can never overflow a shift. `None` on a zero
/// extent or count, a level beyond the shift domain, or arithmetic
/// overflow.
fn typed_mip_span(
    format: TextureFormat,
    width: u32,
    height: u32,
    first_mip: u32,
    mip_count: u32,
) -> Option<(u64, u64)> {
    if width == 0 || height == 0 || mip_count == 0 {
        return None;
    }
    // `level_extent` shifts by the level; keep every level below 32.
    if first_mip.checked_add(mip_count)? > 32 {
        return None;
    }
    let offset = u64::try_from(format.level_offset(width, height, first_mip)).ok()?;
    let mut bytes = 0u64;
    for level in 0..mip_count {
        let (w, h) = TextureFormat::level_extent(width, height, first_mip + level);
        bytes = bytes.checked_add(u64::try_from(format.level_size(w, h)).ok()?)?;
    }
    Some((offset, bytes))
}

// Phoenix CXLIII: experimentally observed GPU-address-backed
// raw buffer SRV. This is not a verified public Xbox ABI.
fn cxliii_parse_raw_srv(raw: &[u8; 48]) -> Option<(u64, u64, u32)> {
    let format = read32(raw, 0);
    let dimension = read32(raw, 4);
    let mapping = read32(raw, 8);
    let first = read64(raw, 16);
    let count = read32(raw, 24);
    let stride = read32(raw, 28);
    let flags = read32(raw, 32);
    let extension = read32(raw, 36);
    let base = read64(raw, 40);

    if format != 39
        || dimension != 1
        || mapping != 5768
        || stride != 0
        || flags != 1
        // PHOENIX_GRAPHICS_BATCH_V3: observed raw views use both extension
        // values (0 and 0xffff).
        // PHOENIX_V82: the boot flow was then measured creating the *same*
        // 32-element R32 raw view twice, once with extension 0
        // (base 0x1d1d34de20, admitted) and once with 0x3ff
        // (base 0x1d1d36de20), which the old predicate refused. The word is
        // not interpreted anywhere below — the view is defined entirely by
        // the base, first element and count — so the admitted set is the
        // three values actually observed, and no bit meaning is claimed.
        || !matches!(extension, 0 | 0xffff | 0x3ff)
        || count == 0
        || base == 0
        || base % 16 != 0
    {
        return None;
    }

    let offset = first.checked_mul(4)?;

    if offset % 16 != 0 {
        return None;
    }

    let bytes = u64::from(count).checked_mul(4)?;
    base.checked_add(offset.checked_add(bytes)?)?;

    Some((base, offset, count))
}

// Phoenix CLXXV: bounded R16_UINT buffer SRV candidate.
fn clxxv_parse_r16_srv(raw: &[u8; 48]) -> Option<(u64, u64, u32)> {
    clxxv_parse_typed_srv(raw, 57, 2)
}

fn clxxv_parse_typed_srv(raw: &[u8; 48], expected_format: u32, element_bytes: u64) -> Option<(u64, u64, u32)> {
    let format = read32(raw, 0);
    if crate::graphics::typed_buffer_element_bytes(format)? != element_bytes {
        return None;
    }
    let dimension = read32(raw, 4);
    let mapping = read32(raw, 8);
    let first = read64(raw, 16);
    let count = read32(raw, 24);
    let stride = read32(raw, 28);
    let flags = read32(raw, 32);
    let extension = read32(raw, 36);
    let base = read64(raw, 40);

    if format != expected_format
        || dimension != 1
        || mapping != 5768
        || stride != 0
        || flags != 0
        // The observed R32_UINT view carries 0x18 in the opaque extension word.
        || (extension != 0 && !(format == 42 && extension == 0x18))
        || count == 0
        || base == 0
        || base % 16 != 0
    {
        return None;
    }

    let offset = first.checked_mul(element_bytes)?;
    let bytes = u64::from(count).checked_mul(element_bytes)?;
    base.checked_add(offset.checked_add(bytes)?)?;

    Some((base, offset, count))
}

#[test]
fn address_typed_buffers_cover_component_families() {
    let mut view = [0u8; 48];
    view[4] = 1;
    view[8..12].copy_from_slice(&5768u32.to_le_bytes());
    view[16] = 2;
    view[24] = 3;
    view[40..48].copy_from_slice(&0x1000u64.to_le_bytes());
    for (format, stride) in [
        (2u32, 16u64), (6, 12), (10, 8), (16, 8), (24, 4), (28, 4),
        (34, 4), (41, 4), (49, 2), (54, 2), (56, 2), (61, 1), (64, 1),
    ] {
        view[..4].copy_from_slice(&format.to_le_bytes());
        assert_eq!(
            clxxv_parse_typed_srv(&view, format, stride),
            Some((0x1000, 2 * stride, 3))
        );
        assert!(clxxv_parse_typed_srv(&view, format, stride * 2).is_none());
    }
    for format in [0u32, 29, 39, 40, 65, 71, 91] {
        view[..4].copy_from_slice(&format.to_le_bytes());
        assert!(clxxv_parse_typed_srv(&view, format, 4).is_none());
    }
}

#[test]
fn typed_r32_srv_checks_extension_and_byte_range() {
    let mut view = [0u8; 48];
    for (offset, value) in [(0, 42u32), (4, 1), (8, 5768), (24, 1), (36, 0x18), (40, 4096)] {
        view[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(clxxv_parse_typed_srv(&view, 42, 4), Some((4096, 0, 1)));
    view[16] = 3;
    assert_eq!(clxxv_parse_typed_srv(&view, 42, 4), Some((4096, 12, 1)));
    view[36] = 0x19;
    assert!(clxxv_parse_typed_srv(&view, 42, 4).is_none());
    view[36] = 0;
    view[16..24].fill(0xff);
    assert!(clxxv_parse_typed_srv(&view, 42, 4).is_none());
}

// Phoenix CLXXVI: resolve a described buffer subrange
// without creating or taking ownership of backing storage.
fn clxxvi_buffer_relative_offset(
    parent_base: u64,
    parent_width: u64,
    view_base: u64,
    view_width: u64,
    element_offset: u64,
    element_bytes: u64,
) -> Option<u64> {
    if view_width == 0 || element_bytes == 0 {
        return None;
    }

    parent_base.checked_add(parent_width)?;
    view_base.checked_add(view_width)?;

    let relative = view_base.checked_sub(parent_base)?;

    if relative.checked_add(view_width)? > parent_width {
        return None;
    }

    if element_offset.checked_add(element_bytes)? > view_width {
        return None;
    }

    relative.checked_add(element_offset)
}

fn reserved_color_pair(resource: u32, view: u32) -> bool {
    // Exact matches still require a known payload size at installation.
    resource == view || block_view_compatible(resource, view) || matches!(
        (resource, view),
        (1, 2..=4) | (5, 6..=8) | (9, 10..=14) | (15, 16..=18)
        | (23, 24 | 25) | (27, 28..=32) | (33, 34..=38) | (39, 41..=43)
        | (48, 49..=52) | (53, 54 | 56..=59) | (60, 61..=64)
        | (90, 87 | 91) | (92, 88 | 93)
    )
}

#[test]
fn reserved_color_pair_preserves_channel_and_depth_boundaries() {
    for pair in [(27, 29), (39, 41), (53, 56), (90, 87), (9, 10), (60, 61)] {
        assert!(reserved_color_pair(pair.0, pair.1));
    }
    for pair in [(27, 87), (90, 28), (39, 40), (53, 55), (28, 29), (60, 65)] {
        assert!(!reserved_color_pair(pair.0, pair.1));
    }
}

/// Only a typeless BC resource may select between its two typed variants.
fn block_view_compatible(resource: u32, view: u32) -> bool {
    let family = match view {
        71 | 72 => 70,
        74 | 75 => 73,
        77 | 78 => 76,
        80 | 81 => 79,
        83 | 84 => 82,
        95 | 96 => 94,
        98 | 99 => 97,
        _ => return false,
    };
    resource == view || resource == family
}

#[test]
fn block_view_rejects_cross_family_and_typeless_views() {
    for family in [70, 73, 76, 79, 82, 94, 97] {
        assert!(block_view_compatible(family, family + 1));
        assert!(block_view_compatible(family, family + 2));
        assert!(block_view_compatible(family + 1, family + 1));
        assert!(!block_view_compatible(family, family));
        assert!(!block_view_compatible(family + 1, family + 2));
    }
    assert!(!block_view_compatible(94, 98));
}

/// Resolve defaults in the local copy only. Buffer, multisample and
/// acceleration-structure unions use these words for different purposes.
fn resolve_texture_defaults(resource: &[u8; 52], view: &mut [u8; 48]) -> Result<(), &'static str> {
    let dimension = read32(view, 4);
    if !matches!((read32(resource, 0), dimension), (2, 2 | 3) | (3, 4 | 5 | 9 | 10) | (4, 8)) {
        return Ok(());
    }
    if read32(view, 0) == 0 {
        view[..4].copy_from_slice(&resource[32..36]);
    }
    if read32(view, 20) == u32::MAX {
        let remaining = u32::from(read16(resource, 30))
            .checked_sub(read32(view, 16))
            .filter(|&count| count > 0)
            .ok_or("empty or undeclared texture mip range")?;
        view[20..24].copy_from_slice(&remaining.to_le_bytes());
    }
    if matches!(dimension, 3 | 5 | 10) && read32(view, 28) == u32::MAX {
        let slices = u32::from(read16(resource, 28))
            .checked_sub(read32(view, 24))
            .filter(|&count| count > 0)
            .ok_or("empty texture array range")?;
        let count = if dimension == 10 {
            if slices % 6 != 0 {
                return Err("incomplete cube array");
            }
            slices / 6
        } else {
            slices
        };
        view[28..32].copy_from_slice(&count.to_le_bytes());
    }
    Ok(())
}

#[test]
fn raw_srv_remaining_array_slices_and_cube_faces() {
    let mut resource = [0; 52];
    resource[0] = 3;
    resource[28] = 12;
    let mut view = [0; 48];
    view[4] = 5;
    view[24] = 6;
    view[28..32].fill(255);
    resolve_texture_defaults(&resource, &mut view).unwrap();
    assert_eq!(read32(&view, 28), 6);
    view[4] = 10;
    view[28..32].fill(255);
    resolve_texture_defaults(&resource, &mut view).unwrap();
    assert_eq!(read32(&view, 28), 1);
    for first in [1, 12, 13] {
        view[24] = first;
        view[28..32].fill(255);
        assert!(resolve_texture_defaults(&resource, &mut view).is_err());
    }
}

#[test]
fn raw_srv_texture_defaults_preserve_buffer_union_and_explicit_formats() {
    let mut resource = [0; 52];
    resource[0] = 3;
    resource[30] = 7;
    resource[32] = 41;
    let mut view = [0; 48];
    view[4] = 4;
    view[16] = 2;
    view[20..24].fill(255);
    resolve_texture_defaults(&resource, &mut view).unwrap();
    assert_eq!(read32(&view, 0), 41);
    assert_eq!(read32(&view, 20), 5);
    view[0] = 42;
    resolve_texture_defaults(&resource, &mut view).unwrap();
    assert_eq!(read32(&view, 0), 42);
    view[16] = 7;
    view[20..24].fill(255);
    assert!(resolve_texture_defaults(&resource, &mut view).is_err());
    resource[0] = 1;
    view[4] = 1;
    view[0] = 0;
    let original = view;
    resolve_texture_defaults(&resource, &mut view).unwrap();
    assert_eq!(view, original);
}

// Walk independent B-tree leaves from both ends so the CPU can overlap
// node loads. Only use for order-independent searches: first-match texture
// resolution and diagnostics still require ascending COM address order.
fn raw_srv_resources(objects: &Objects) -> impl Iterator<Item = (&Object, &ResourceInfo)> {
    let mut entries = objects.0.values();
    std::iter::from_fn(move || {
        if entries.len() & 1 == 0 {
            entries.next()
        } else {
            entries.next_back()
        }
    })
    .filter_map(|obj| Some((obj, obj.resource.as_ref()?)))
}

fn raw_srv_upload_overlaps(lo: u64, bytes: usize, base: u64, end: u64) -> bool {
    lo.checked_add(bytes as u64)
        .is_none_or(|hi| base < hi && lo < end)
}

fn raw_srv_structured_conflict(objects: &Objects, device: u64, base: u64, end: u64) -> bool {
    raw_srv_resources(objects).any(|(_, info)| {
        info.upload.is_some_and(|lo| {
            let Some(hi) = lo.checked_add(info.bytes as u64) else {
                return true;
            };
            base < hi
                && lo < end
                && !(info.device_ptr == device
                    && info.dimension == ResourceDimension::Buffer
                    && lo <= base
                    && end <= hi)
        })
    })
}

fn cxliii_create_raw_srv_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled {
        return Err(FAULT);
    }

    let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

    let result = (|| -> Result<(), &'static str> {
        if a.rdx == 0 || a.r8 == 0 {
            return Err("missing resource or view description");
        }

        let mut resource_desc = [0u8; 52];
        let mut view_desc = [0u8; 48];

        m.read_bytes(a.rdx, &mut resource_desc)
            .map_err(|_| "unreadable resource description")?;

        m.read_bytes(a.r8, &mut view_desc)
            .map_err(|_| "unreadable extended SRV description")?;
        resolve_texture_defaults(&resource_desc, &mut view_desc)?;
        let experimental = super::xg_linear_computer::experimental_xg_enabled();

        // V22: distinct 1D sRGB SRV. No implicit 2D or UNORM conversion.
        let mut srgb_raw = [0u8; 56];
        srgb_raw[..52].copy_from_slice(&resource_desc);
        if experimental
            && super::xg_linear_computer::phoenix_v22_1d_mode(&srgb_raw).is_some()
        {
            if read32(&view_desc, 0) != 29
                || read32(&view_desc, 4) != 2
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
                || read32(&view_desc, 24) != 0
            {
                return Err("V22 unsupported sRGB 1D view");
            }
            let width = read64(&srgb_raw, 16) as u32;
            let base = read64(&view_desc, 40);
            if super::xg_linear_computer::phoenix_v4_surface_allocation(&srgb_raw)
                != Some((65536, 65536))
            {
                return Err("V22 allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V22 invalid device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V22 invalid SRV destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v22_create_srgb_1d_srv(dev, m, base, width, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V22 sRGB 1D descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V22-SRGB-1D] width={width} base={base:#x} bytes=65536 slot={slot:?} guest_execution=unsupported"
            );
            return Ok(());
        }

        // V21: generalized whole-resource singleton arrays; distinguish cubes
        // from ordinary array views. Reject partial/multi-mip unions here.
        let mut array_raw = [0u8; 56];
        array_raw[..52].copy_from_slice(&resource_desc);
        if experimental
            && super::xg_linear_computer::phoenix_v21_array_mode(&array_raw).is_some()
        {
            let layers = u32::from(read16(&array_raw, 28));
            let dim = read32(&view_desc, 4);
            if read32(&view_desc, 0) != 28
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
                || read32(&view_desc, 24) != 0
            {
                return Err("V21 array format/mapping/mip mismatch");
            }
            match dim {
                5 if read32(&view_desc, 28) == layers
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                9 if layers == 6 => {}
                10 if layers >= 12
                    && layers % 6 == 0
                    && read32(&view_desc, 28) == layers / 6
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                _ => return Err("V21 unsupported array view union"),
            }
            let base = read64(&view_desc, 40);
            let bytes = u64::from(layers)
                .checked_mul(4096)
                .ok_or("V21 array size overflow")?;
            if super::xg_linear_computer::phoenix_v4_surface_allocation(&array_raw)
                != Some((bytes, 4096))
            {
                return Err("V21 array allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V21 invalid array device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V21 invalid array destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v21_create_array_srv(dev, m, base, dim, layers, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V21 array descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V21-ARRAY-SRV] base={base:#x} bytes={bytes} layers={layers} dimension={dim} slot={slot:?} guest_execution=unsupported"
            );
            return Ok(());
        }

        // V19: retain exact cube/array view identity for the six-slice host
        // layout. This is descriptor admission, not a working cube sampler.
        let mut cube_raw = [0u8; 56];
        cube_raw[..52].copy_from_slice(&resource_desc);
        if experimental
            && super::xg_linear_computer::phoenix_v19_cube_mode(&cube_raw).is_some()
        {
            if read16(&cube_raw, 28) == 12 {
                let dim = read32(&view_desc, 4);
                if read32(&view_desc, 0) != 28
                    || read32(&view_desc, 8) != 5768
                    || read32(&view_desc, 16) != 0
                    || read32(&view_desc, 20) != 1
                    || read32(&view_desc, 24) != 0
                    || read32(&view_desc, 32) != 0
                    || read32(&view_desc, 36) != 0
                {
                    return Err("V20 cube-array format/mapping/mip/range mismatch");
                }
                match dim {
                    10 if read32(&view_desc, 28) == 2 => {} // whole TextureCubeArray: two cubes
                    5 if read32(&view_desc, 28) == 12 => {} // whole Texture2DArray: twelve slices
                    _ => return Err("V20 unsupported cube-array view union"),
                }
                let base = read64(&view_desc, 40);
                if super::xg_linear_computer::phoenix_v4_surface_allocation(&cube_raw)
                    != Some((49152, 4096))
                {
                    return Err("V20 cube-array allocation mismatch");
                }
                let o = objects.lock().unwrap();
                let device =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .ok_or("V20 invalid device")?
                        .handle;
                let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                    .ok_or("V20 invalid destination")?;
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v20_create_cube_array_srv(
                        device,
                        m,
                        base,
                        dim,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "V20 cube-array descriptor rejected")?;
                eprintln!(
                    "[PHOENIX-V20-CUBE-ARRAY-SRV] base={base:#x} bytes=49152 faces=12 dimension={dim} slot={slot:?} execution=unsupported"
                );
                return Ok(());
            }
            let dim = read32(&view_desc, 4);
            if read32(&view_desc, 0) != 28
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || read32(&view_desc, 20) != 1
            {
                return Err("V19 cube format/mapping/mip mismatch");
            }
            match dim {
                9 if read32(&view_desc, 24) == 0 => {} // TextureCube: min LOD 0
                5 if read32(&view_desc, 24) == 0
                    && read32(&view_desc, 28) == 6
                    && read32(&view_desc, 32) == 0
                    && read32(&view_desc, 36) == 0 => {}
                _ => return Err("V19 unsupported cube/array view union"),
            }
            let base = read64(&view_desc, 40);
            let shape = super::xg_linear_computer::phoenix_v4_surface_allocation(&cube_raw)
                .ok_or("V19 cube allocation")?;
            if shape != (24576, 4096) {
                return Err("V19 cube allocation mismatch");
            }
            let o = objects.lock().unwrap();
            let device =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V19 invalid cube device")?
                    .handle;
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V19 invalid cube destination")?;
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v19_create_cube_srv(device, m, base, dim, CpuDescriptorHandle(a.r9))
                .map_err(|_| "V19 cube descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V19-CUBE-SRV] base={base:#x} bytes=24576 faces=6 dimension={dim} slot={slot:?} execution=unsupported"
            );
            return Ok(());
        }

        // Phoenix CLXXIV: bounded raw SRV diagnostics.
        if trace {
            eprintln!(
                "[CLXXIV] RawSrvX caller={:#x?} resource_words={:08x?} view_words={:08x?}",
                m.read_u64(a.rsp).ok(),
                (0..13)
                    .map(|i| read32(&resource_desc, i * 4))
                    .collect::<Vec<_>>(),
                (0..12)
                    .map(|i| read32(&view_desc, i * 4))
                    .collect::<Vec<_>>(),
            );

            eprintln!(
                "[CLXXIV] RawSrvX format={} dimension={} mapping={:#x} first={} count={} stride={} flags={:#x} extension={:#x} base={:#x} width={}",
                read32(&view_desc, 0),
                read32(&view_desc, 4),
                read32(&view_desc, 8),
                read64(&view_desc, 16),
                read32(&view_desc, 24),
                read32(&view_desc, 28),
                read32(&view_desc, 32),
                read32(&view_desc, 36),
                read64(&view_desc, 40),
                read64(&resource_desc, 16),
            );
        }

        // PHOENIX_V70_RAWNULL_SRV: the guest creates a placeholder RawSrvX
        // for an R9G9B9E5 (DXGI 67) 1280x720 layout-0x102 texture with view
        // base 0 and no backing resource anywhere in the session (rerun
        // #23). That is a null descriptor: install an unbound Texture2D SRV
        // (reads return zero on the executing path's null handling) instead
        // of rejecting the whole call. Bounded to the observed shape.
        if experimental
            && read32(&resource_desc, 0) == 3
            && read32(&resource_desc, 32) == 67
            && read32(&resource_desc, 36) == 1
            && read32(&resource_desc, 40) == 0
            && read32(&resource_desc, 44) == 0x102
            && read16(&resource_desc, 28) == 1
            && read16(&resource_desc, 30) == 1
            && (1..=16384).contains(&read64(&resource_desc, 16))
            && (1..=16384).contains(&u64::from(read32(&resource_desc, 24)))
            && read32(&view_desc, 0) == 67
            && read32(&view_desc, 4) == 4
            && read32(&view_desc, 8) == 5768
            && read32(&view_desc, 16) == 0
            && read32(&view_desc, 20) == 1
            && read32(&view_desc, 24) == 0
            && read32(&view_desc, 28) == 0
            && read32(&view_desc, 32) == 0
            && read32(&view_desc, 36) == 0
            && read64(&view_desc, 40) == 0
        {
            let o = objects.lock().unwrap();
            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("V70 null RawSrvX destination")?;
            drop(o);
            state
                .graphics
                .lock()
                .unwrap()
                .create_null_shader_resource_view(
                    crate::graphics::SrvDimension::Texture2D,
                    67,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "V70 null RawSrvX descriptor rejected")?;
            eprintln!(
                "[PHOENIX-V70-RAWNULL-SRV] format=67 base=0 null=true slot={slot:?} execution=unsupported"
            );
            return Ok(());
        }

        // PHOENIX_V79_RAW_SRV_PLACED_LINEAR0X100: placed linear-layout
        // (0x100) texture created via CreatePlacedResourceX, viewed through
        // the address-less Xbox RawSrvX ABI (view base word 0, dimension
        // TEXTURE2D, explicit mip range — witness fmt41 128x72, 7 mips).
        // Resolve the object by resource-description equality and install
        // the same Descriptor::Srv the resource-pointer CreateSrv path
        // installs for placed resources. Fail closed on zero/ambiguous
        // matches (falls through to the existing rejects below).
        // No environment gate: admission below requires an exact
        // placed-object identity match (same device, dimension, format,
        // extent and descriptor bytes) inside the placement registry, and
        // the sampled read then live-reads that placed guest span. Without
        // a match this branch falls through to the existing rejects, so
        // the placed identity itself is the proof.
        if read32(&resource_desc, 0) == 3
            && read64(&view_desc, 40) == 0
            && read32(&view_desc, 0) == read32(&resource_desc, 32)
            && read32(&view_desc, 4) == 4
            && read32(&view_desc, 8) == 5768
            && read32(&view_desc, 24) == 0
            && read32(&view_desc, 28) == 0
            && read32(&view_desc, 32) == 0
            && read32(&view_desc, 36) == 0
        {
            let mut raw = [0u8; 56];
            raw[..52].copy_from_slice(&resource_desc);
            if super::xg_linear_computer::phoenix_v4_surface_mode(&raw) == Some(0x100) {
                let o = objects.lock().unwrap();
                // Placed descs are stored with [4..8] and [52..56] zeroed;
                // compare the remaining bytes and cross-check ResourceInfo.
                // The guest re-registers identical textures at new VAs and
                // views each immediately after placing it (run4 witness),
                // so ambiguity resolves to the most recently created
                // matching object (highest handle id).
                let mut matches = o.0.values().filter_map(|obj| {
                    let info = obj.resource.as_ref()?;
                    let placed = obj.cxxviii_placed_desc.as_ref()?;
                    if info.device_ptr != a.rcx
                        || info.dimension != ResourceDimension::Texture2D
                        || info.format != read32(&view_desc, 0)
                        || info.width != read64(&resource_desc, 16)
                        || info.height != read32(&resource_desc, 24)
                        || placed[0] != raw[0]
                        || placed[8..52] != raw[8..52]
                    {
                        return None;
                    }
                    Some(obj.handle)
                });
                let handle = matches.max_by_key(|h| h.id);
                if let Some(handle) = handle {
                    let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                        .ok_or("V79 placed RawSrvX destination")?;
                    drop(o);
                    state
                        .graphics
                        .lock()
                        .unwrap()
                        .create_shader_resource_view(
                            handle,
                            &ShaderResourceViewDesc {
                                format: read32(&view_desc, 0),
                                view_dimension: SrvDimension::Texture2D,
                                most_detailed_mip: read32(&view_desc, 16),
                                mip_levels: read32(&view_desc, 20),
                            },
                            CpuDescriptorHandle(a.r9),
                        )
                        .map_err(|_| "V79 placed RawSrvX descriptor rejected")?;
                    eprintln!(
                        "[PHOENIX-V79-RAW-SRV-PLACED] format={} first_mip={} mip_levels={} handle={handle:?} slot={slot:?}",
                        read32(&view_desc, 0),
                        read32(&view_desc, 16),
                        read32(&view_desc, 20)
                    );
                    return Ok(());
                }
                // Zero or ambiguous matches: fall through to existing rejects.
            }
        }

        // PHOENIX_GRAPHICS_BATCH_V6: bounded R8/RGBA8 borrowed texture admission.
        // Do not interpret Texture2D union members as buffer fields.
        if matches!(read32(&resource_desc, 0), 3 | 4) {
            // Borrowed-standard proof, no environment gate: the
            // mode/format/view shape checks below, a nonzero base (from
            // the view or the placed registry) at the surface alignment,
            // and a verified live guest span must all hold before the
            // borrowed resource is bound to that base and live-read at
            // draw. The typed-format sub-path, which records a descriptor
            // over the span but binds no sampled backing, stays gated.
            let mut raw = [0u8; 56];
            raw[..52].copy_from_slice(&resource_desc);

            let format = read32(&view_desc, 0);
            let resource_format = read32(&raw, 32);
            let dimension = read32(&view_desc, 4);
            if experimental
                && matches!((read32(&raw, 0), dimension), (3, 4 | 5 | 9 | 10) | (4, 8))
                && reserved_color_pair(resource_format, format)
                && read64(&raw, 8) == 0
                && read64(&raw, 36) == 1 && read32(&raw, 44) == 0x105
                && read32(&raw, 48) == 0x300000
                && read32(&view_desc, 8) == 5768
                && view_desc[32..40] == [0; 8]
                && m.uncommitted_gpu_span(read64(&view_desc, 40), 1)
            {
                let (first_slice, view_count) = match dimension {
                    5 | 10 => (read32(&view_desc, 24), read32(&view_desc, 28)),
                    _ if view_desc[24..32] == [0; 8] => (0, 1),
                    _ => return Err("unsupported reserved texture plane or LOD"),
                };
                let o = objects.lock().unwrap();
                let device = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device)
                    .ok_or("invalid reserved texture device")?.handle;
                decode_view_heap_slot(&o, state, a.rcx, a.r9)
                    .ok_or("invalid reserved texture destination")?;
                state.graphics.lock().unwrap().record_reserved_texture(
                    device, m, read64(&view_desc, 40), format,
                    u32::try_from(read64(&raw, 16)).map_err(|_| "texture width overflow")?,
                    read32(&raw, 24), read16(&raw, 30), read32(&view_desc, 16),
                    read32(&view_desc, 20), dimension, read16(&raw, 28), first_slice, view_count,
                    CpuDescriptorHandle(a.r9),
                ).map_err(|_| "reserved texture range or destination rejected")?;
                return Ok(());
            }
            if experimental && let Some(bytes) = volume_srv_payload(&raw, &view_desc) {
                let o = objects.lock().unwrap();
                let device = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device)
                    .ok_or("invalid volume SRV device")?.handle;
                decode_view_heap_slot(&o, state, a.rcx, a.r9)
                    .ok_or("invalid volume SRV destination")?;
                state.graphics.lock().unwrap().phoenix_v9_create_typed_texture_srv(
                    device, m, read64(&view_desc, 40), bytes, read64(&raw, 16) as u32,
                    read32(&raw, 24), read16(&raw, 28), 10, 4, CpuDescriptorHandle(a.r9),
                ).map_err(|error| {
                    eprintln!("[volume-srv] dest={:#x} error={error:?}", a.r9);
                    "volume SRV backing or destination rejected"
                })?;
                eprintln!("[volume-srv] recorded base={:#x} bytes={bytes} sampling=unsupported", read64(&view_desc, 40));
                return Ok(());
            }

            let single_level_metadata = matches!(resource_format, 2 | 56) && read32(&raw, 0) == 3;
            let mode = super::xg_linear_computer::phoenix_v4_surface_mode(&raw)
                .or_else(|| (single_level_metadata && read32(&raw, 44) == 0x102).then_some(0x102))
                .ok_or("unsupported address texture resource")?;

            // PHOENIX_GRAPHICS_BATCH_V7: UINT view identity is not normalized sampling.
            let volume = read32(&raw, 0) == 4;
            let guest_format = read32(&raw, 32);
            let route = texture_srv_route(guest_format, volume)
                .ok_or("unsupported address texture format")?;
            let format = match route {
                TextureSrvRoute::Executable(format) => Some(format),
                TextureSrvRoute::TypedMetadata(_) => None,
                TextureSrvRoute::Refused(name) => {
                    // PHOENIX_NATIVE_BATCH_V9: a format the TextureFormat
                    // table cannot name has no typed descriptor that could
                    // ever be sampled; say so by name and fail the call
                    // instead of installing an unexecutable view.
                    eprintln!(
                        "[PHOENIX-V9-TYPED-REFUSE] format={guest_format} name={name} reason=no TextureFormat variant"
                    );
                    return Err("typed texture format has no TextureFormat mapping");
                }
            };
            // PHOENIX_V79_SLOT70_LINEAR0X100: phoenix_v4_surface_mode
            // returns 0x100 for the placed linear class (fmt41 128x72/7mip
            // witness in xg_linear_computer.rs) and the guest's Texture2D
            // view carries MipLevels=7 at +20, not 1. Both are the measured
            // shape; the previous 0x105/MipLevels==1 gate rejected the only
            // placed texture this guest registers, faulting its worker.
            if (!single_level_metadata && !matches!(mode, 0x100 | 0x105))
                || (single_level_metadata && read32(&view_desc, 20) != 1)
                || read32(&view_desc, 0) != read32(&raw, 32)
                || read32(&view_desc, 4) != if volume { 8 } else { 4 }
                || read32(&view_desc, 8) != 5768
                || read32(&view_desc, 16) != 0
                || !matches!(read32(&view_desc, 20), 1..=16)
                || read32(&view_desc, 24) != 0
                || read32(&view_desc, 28) != 0
                || read32(&view_desc, 32) != 0
                || read32(&view_desc, 36) != 0
            {
                return Err("unsupported sampled texture view description");
            }

            let mut base = read64(&view_desc, 40);

            let (bytes, alignment) = if single_level_metadata {
                super::xg_linear_computer::typed_2d_metadata_allocation(&raw)
            } else {
                super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
            }.ok_or("invalid address texture allocation")?;

            // PHOENIX_V79_SLOT70_LINEAR0X100_SRVBASE: placed linear views
            // carry base=0; the guest VA is the placement registry entry
            // for this exact (device, extent, format, mips) shape.
            if base == 0 {
                let device = {
                    let o = objects.lock().unwrap();
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::Device)
                        .map(|x| x.handle)
                };
                if let Some(device) = device {
                    base = state
                        .graphics
                        .lock()
                        .unwrap()
                        .phoenix_v79_resolve_placed_texture_base(
                            device,
                            read64(&raw, 16),
                            read32(&raw, 24),
                            read32(&raw, 32),
                            u32::from(read16(&raw, 30)),
                        )
                        .unwrap_or(0);
                }
            }

            if base == 0 || base % alignment != 0 || base.checked_add(bytes).is_none() {
                return Err("invalid address texture backing");
            }

            if !m.cxxviii_is_physical_span(base, bytes)
                && m.clxxvii_sparse_backing(base, bytes).is_none()
            {
                return Err("no live allocation for address texture");
            }

            let o = objects.lock().unwrap();

            let device =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("invalid texture SRV device")?
                    .handle;

            let slot = decode_view_heap_slot(&o, state, a.rcx, a.r9)
                .ok_or("invalid texture SRV destination")?;

            if format.is_none() {
                let TextureSrvRoute::TypedMetadata(typed) = route else {
                    return Err("missing typed texture metadata");
                };
                if !experimental {
                    return Err("experimental typed texture SRV disabled");
                }
                // Validate the view's mip range against the typed format's
                // level table before recording it. Element and level sizes
                // come from the TextureFormat entry, so a range that cannot
                // fit the described allocation is refused here instead of
                // being stored as impossible metadata.
                let width = u32::try_from(read64(&raw, 16))
                    .map_err(|_| "typed texture width overflow")?;
                let height = read32(&raw, 24);
                let first_mip = read32(&view_desc, 16);
                let mip_count = read32(&view_desc, 20);
                let (mip_offset, mip_bytes) =
                    typed_mip_span(typed, width, height, first_mip, mip_count)
                        .ok_or("typed texture mip range does not fit the surface")?;
                let mip_end = mip_offset
                    .checked_add(mip_bytes)
                    .ok_or("typed texture mip range overflow")?;
                if mip_end > bytes {
                    eprintln!(
                        "[PHOENIX-V9-TYPED-REFUSE] format={guest_format} typed={typed:?} mip={first_mip}+{mip_count} span={mip_offset:#x}+{mip_bytes} allocation={bytes} reason=mip range exceeds the allocation"
                    );
                    return Err("typed texture mip range exceeds the allocation");
                }
                state
                    .graphics
                    .lock()
                    .unwrap()
                    .phoenix_v9_create_typed_texture_srv(
                        device,
                        m,
                        base,
                        bytes,
                        width,
                        height,
                        read16(&raw, 28),
                        guest_format,
                        read32(&raw, 0),
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "typed texture view rejected")?;
                eprintln!(
                    "[PHOENIX-V9-TYPED-SRV] format={guest_format} typed={typed:?} base={base:#x} bytes={bytes} mip={first_mip}+{mip_count} span={mip_offset:#x}+{mip_bytes} slot={slot:?} execution=unsupported"
                );
                return Ok(());
            }
            let format = format.ok_or("missing texture format")?;
            state
                .graphics
                .lock()
                .unwrap()
                .create_address_texture_srv(
                    device,
                    m,
                    base,
                    read64(&raw, 16) as u32,
                    read32(&raw, 24),
                    format,
                    // PHOENIX_V81: `mode` 0x100 is the linear class; a linear
                    // guest surface has no tile grid, so it takes the linear
                    // borrowed path instead of the 256-texel tiled one.
                    mode == 0x100,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|e| {
                    eprintln!(
                        "[V6-SRV-REJECT] base={base:#x} {}x{} fmt={format:?} bytes={bytes} mode={mode:#x} err={e:?}",
                        read64(&raw, 16) as u32,
                        read32(&raw, 24)
                    );
                    "borrowed sampled texture SRV rejected"
                })?;

            eprintln!(
                "[PHOENIX-V6-SRV] format={format:?} base={base:#x} bytes={bytes} mode={mode:#x} slot={slot:?}"
            );

            // Publish the encoded console record for the admitted
            // RGBA8 shape (no-op for other formats); see
            // `write_srv_guest_record`.
            write_srv_guest_record(state, m, a.r9, Some(slot), "PHOENIX-SRV-RECORD-WRITE");

            return Ok(());
        }

        // Console raw SRV over a TEXTURE2D description (measured wave-29:
        // dim=2, fmt65, 128x1): resolve the placed texture by backing span
        // and admit the same raw/typed view parse as buffers.
        if read32(&resource_desc, 0) == 2 {
            let tex_width = read64(&resource_desc, 16);
            let tex_height = read32(&resource_desc, 24);
            let tex_format = read32(&resource_desc, 32);
            let parsed = cxliii_parse_raw_srv(&view_desc)
                .map(|(b, o, c)| (b, o, c, 4u64))
                .or_else(|| {
                    clxxv_parse_typed_srv(&view_desc, 57, 2).map(|(b, o, c)| (b, o, c, 2u64))
                })
                .or_else(|| {
                    clxxv_parse_typed_srv(&view_desc, 62, 1).map(|(b, o, c)| (b, o, c, 1u64))
                })
                .or_else(|| {
                    // Measured wave-30: TEXTURE2D view (dim=2) matching the
                    // resource format (fmt65 R8_UNORM_SRGB), flags/ext 0,
                    // base at offset 40, whole-texture extent. No
                    // R8UnormSrgb TextureFormat variant exists yet, so
                    // admission is the raw-buffer descriptor record.
                    let base = read64(&view_desc, 40);
                    if read32(&view_desc, 0) == tex_format
                        && read32(&view_desc, 4) == 2
                        && read32(&view_desc, 32) == 0
                        && read32(&view_desc, 36) == 0
                        && base != 0
                        && base % 16 == 0
                        && tex_width > 0
                        && tex_height > 0
                    {
                        let texels = tex_width.checked_mul(u64::from(tex_height))?;
                        let count = u32::try_from(texels).ok()?;
                        Some((base, 0, count, 1u64))
                    } else {
                        None
                    }
                });
            let Some((base, offset, count, elem)) = parsed else {
                eprintln!(
                    "[CXLIII-TEXRAW-REJECT] tex {tex_width}x{tex_height} fmt={tex_format} res={:?} view_fmt={} view_dim={} view_flags={} view_ext={:#x} view_count={} view_base={:#x}",
                    (0..13).map(|i| read32(&resource_desc, i * 4)).collect::<Vec<_>>(),
                    read32(&view_desc, 0),
                    read32(&view_desc, 4),
                    read32(&view_desc, 32),
                    read32(&view_desc, 36),
                    read32(&view_desc, 24),
                    read64(&view_desc, 40)
                );
                eprintln!(
                    "[CXLIII-TEXRAW-REJECT] view_words32={:?} view_first={:#x}",
                    (0..12).map(|i| read32(&view_desc, i * 4)).collect::<Vec<_>>(),
                    read64(&view_desc, 16)
                );
                return Err("texture raw SRV view layout unsupported");
            };
            if tex_width == 0 || tex_height == 0 {
                return Err("texture raw SRV empty description");
            }
            let bytes = u64::from(count)
                .checked_mul(elem)
                .ok_or("texture raw SRV size overflow")?;
            let end = offset
                .checked_add(bytes)
                .ok_or("texture raw SRV range overflow")?;
            let o = objects.lock().unwrap();
            let device = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device);
            if device.is_none() {
                return Err("texture raw SRV invalid device");
            }
            let slot =
                decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or("texture raw SRV destination")?;
            let dev_graphics = device.map(|x| x.handle);
            let found = o.0.values().find_map(|obj| {
                let info = obj.resource.as_ref()?;
                let lo = info.upload?;
                if info.device_ptr != a.rcx
                    || info.dimension == ResourceDimension::Buffer
                {
                    return None;
                }
                let rel = base.checked_sub(lo)?;
                let rel_end = rel.checked_add(end)?;
                (rel_end <= info.bytes as u64).then_some((obj.handle, rel))
            });
            let found = match found {
                Some(f) => Some(f),
                None => {
                    // Placed MSAA textures carry upload=None in
                    // ResourceInfo; resolve via graphics registry.
                    drop(o);
                    dev_graphics.and_then(|dev| {
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_find_backing_texture(dev, base, end)
                    })
                }
            };
            let Some((handle, relative)) = found else {
                // No owning Xenora resource resolves, but the guest span
                // may still be live heap memory (suballocation gap). Admit
                // a sparse descriptor record ONLY over a verified live
                // span. Execution supports the fmt65 (A8_UNORM)
                // TEXTURE2D shape (1 byte/texel) by reading the span live
                // from guest memory; other shapes keep failing honestly
                // at draw time (see `read_sparse_texture_srv_level`).
                let live_span = m.cxxviii_is_physical_span(base, end)
                    || m.clxxvii_sparse_backing(base, end).is_some();
                if live_span {
                    if let Some(dev) = dev_graphics {
                        let texture_width = u32::try_from(tex_width)
                            .map_err(|_| "texture raw SRV description overflow")?;
                        let texture_height = u32::try_from(tex_height)
                            .map_err(|_| "texture raw SRV description overflow")?;
                        let texel_base = base
                            .checked_add(offset)
                            .ok_or("texture raw SRV range overflow")?;
                        state
                            .graphics
                            .lock()
                            .unwrap()
                            .create_sparse_texture_srv(
                                dev,
                                texel_base,
                                bytes,
                                tex_format,
                                read32(&view_desc, 4),
                                texture_width,
                                texture_height,
                                CpuDescriptorHandle(a.r9),
                            )
                            .map_err(|_| "sparse texture SRV installation rejected")?;
                        // Sampled: this line fired once per slot per heap
                        // and flooded the log on titles creating the view
                        // in a loop. First eight plus every 120th, like
                        // the other sampled diagnostics in the loader.
                        static TEXRAW_SPARSE_LOG: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let sparse_log = TEXRAW_SPARSE_LOG
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        if sparse_log <= 8 || sparse_log % 120 == 0 {
                            eprintln!(
                                "[CXLIII-TEXRAW-SPARSE] #{sparse_log} tex={tex_width}x{tex_height} fmt={tex_format} base={texel_base:#x} bytes={bytes:#x} slot={slot:?} execution=a8-sparse"
                            );
                        }
                        return Ok(());
                    }
                }
                // Only rejected views need the nearest-upload diagnostic.
                // The registry lock was released before the graphics lookup.
                let mut near: Vec<_> = objects.lock().unwrap().0.values().filter_map(|obj| {
                    let info = obj.resource.as_ref()?;
                    let lo = info.upload?;
                    Some((lo.abs_diff(base), lo, info.bytes as u64))
                }).collect();
                near.sort_unstable();
                near.truncate(6);
                eprintln!(
                    "[CXLIII-TEXRAW-REJECT] no placed texture contains base={base:#x} end=+{end:#x} tex={tex_width}x{tex_height} fmt={tex_format} live_span={live_span} nearest_uploads={near:?}"
                );
                return Err("texture raw SRV backing not found");
            };
            state
                .graphics
                .lock()
                .unwrap()
                .create_texture_raw_buffer_view(
                    handle,
                    relative,
                    count,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "texture raw SRV installation rejected")?;
            eprintln!(
                "[CXLIII-TEXRAW] tex={tex_width}x{tex_height} fmt={tex_format} base={base:#x} elem={elem} count={count} slot={slot:?} execution=unsupported"
            );
            return Ok(());
        }

        let width = read64(&resource_desc, 16);

        if read32(&resource_desc, 0) != 1
            || width == 0
            || read32(&resource_desc, 24) != 1
            || read16(&resource_desc, 28) != 1
            || read16(&resource_desc, 30) != 1
            || read32(&resource_desc, 32) != 0
            || read32(&resource_desc, 36) != 1
            || read32(&resource_desc, 40) != 0
            || read32(&resource_desc, 44) != 1
        {
            eprintln!(
                "[CXLIII-RES-REJECT] words32={:?} h16_28={} h16_30={}",
                (0..13).map(|i| read32(&resource_desc, i * 4)).collect::<Vec<_>>(),
                read16(&resource_desc, 28),
                read16(&resource_desc, 30)
            );
            return Err("unsupported buffer resource description");
        }

        // V23: structured SRV (UNKNOWN format, nonzero structure stride).
        // Preserve byte stride; do not reinterpret as R32_TYPELESS raw view.
        if read32(&view_desc, 0) == 0 && read32(&view_desc, 4) == 1 && read32(&view_desc, 28) != 0 {
            if std::env::var_os("XENORA_CLXXVII_ADDRESS_SRV").as_deref()
                != Some(std::ffi::OsStr::new("1"))
            {
                return Err("structured address SRV disabled");
            }
            let first = read64(&view_desc, 16);
            let count = read32(&view_desc, 24);
            let stride = read32(&view_desc, 28);
            let base = read64(&view_desc, 40);
            // Preserve the observed extension words as opaque metadata.
            // They do not establish shader execution semantics.
            let extension = read32(&view_desc, 36);
            if read32(&view_desc, 8) != 5768
                || read32(&view_desc, 32) != 0
                || !structured_srv_extension_supported(extension)
                || read32(&resource_desc, 48) != 0
            {
                return Err("V23 structured SRV flags/mapping");
            }
            let (address, bytes) = crate::graphics::GraphicsContext::phoenix_v23_structured_range(
                base, width, first, count, stride,
            )
            .ok_or("V23 structured SRV range")?;
            let end = base.checked_add(width).ok_or("V23 buffer range overflow")?;
            let o = objects.lock().unwrap();
            let dev =
                o.0.get(&a.rcx)
                    .filter(|x| x.kind == Kind::Device)
                    .ok_or("V23 invalid device")?
                    .handle;
            let slot =
                decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or("V23 invalid destination")?;
            // A borrowed view may refer to a containing same-device buffer,
            // but cannot overlap a texture, foreign resource or partial buffer.
            if raw_srv_structured_conflict(&o, a.rcx, base, end) {
                return Err("V23 structured buffer conflicts with live resource");
            }
            state
                .graphics
                .lock()
                .unwrap()
                .phoenix_v23_create_structured_srv(
                    dev,
                    m,
                    base,
                    width,
                    first,
                    count,
                    stride,
                    extension,
                    CpuDescriptorHandle(a.r9),
                )
                .map_err(|_| "V23 structured view backing or destination rejected")?;
            if trace {
                eprintln!(
                    "[PHOENIX-V23-STRUCTURED-SRV] base={base:#x} address={address:#x} bytes={bytes} stride={stride} count={count} extension={extension:#x} slot={slot:?} guest_execution=unsupported"
                );
            }
            return Ok(());
        }

        let view_format = read32(&view_desc, 0);
        let typed_stride = crate::graphics::typed_buffer_element_bytes(view_format)
            .filter(|_| std::env::var_os("XENORA_CLXXV_TYPED_SRV").is_some_and(|v| v == "1"));
        let typed = typed_stride.is_some();
        // The raw parser below accepts only R32_TYPELESS with the RAW flag.
        let element_bytes = typed_stride.unwrap_or(4);
        let (base, offset, count) = if typed {
            clxxv_parse_typed_srv(&view_desc, view_format, element_bytes)
                .ok_or("unsupported typed SRV layout")?
        } else {
            match cxliii_parse_raw_srv(&view_desc) {
                Some(parsed) => parsed,
                None => {
                    eprintln!(
                        "[CXLIII-RAW-REJECT] fmt={} dim={} mapping={} first={:#x} count={} stride={} flags={} ext={:#x} base={:#x} res_words={:?}",
                        read32(&view_desc, 0),
                        read32(&view_desc, 4),
                        read32(&view_desc, 8),
                        read64(&view_desc, 16),
                        read32(&view_desc, 24),
                        read32(&view_desc, 28),
                        read32(&view_desc, 32),
                        read32(&view_desc, 36),
                        read64(&view_desc, 40),
                        (0..12).map(|i| read32(&resource_desc, i * 4)).collect::<Vec<_>>()
                    );
                    return Err("unsupported extended raw SRV layout");
                }
            }
        };

        let bytes = u64::from(count)
            .checked_mul(element_bytes)
            .ok_or("view size overflow")?;

        let end = offset.checked_add(bytes).ok_or("view range overflow")?;

        if end > width {
            return Err("view exceeds described buffer");
        }

        let o = objects.lock().unwrap();

        let device = o.0.get(&a.rcx).filter(|x| x.kind == Kind::Device);
        if device.is_none() {
            return Err("invalid device");
        }

        let slot =
            decode_view_heap_slot(&o, state, a.rcx, a.r9).ok_or("invalid destination heap slot")?;

        // Resolve only an existing, matching placed buffer.
        // Never manufacture a resource for an unknown GPU address.

        // A sparse fallback needs proof that no upload overlaps, including
        // uploads on other devices. Gather it during the candidate search.
        let described_end = base.checked_add(width);
        let mut overlaps_resource = false;
        let mut candidate = None;
        for (obj, info) in raw_srv_resources(&o) {
            let Some(parent_base) = info.upload else { continue };
            // A containing buffer must also overlap the described span.
            // Overflow still blocks sparse fallback, even on another device.
            let Some(end) = described_end else { continue };
            if !raw_srv_upload_overlaps(parent_base, info.bytes, base, end) {
                continue;
            }
            overlaps_resource = true;

            if obj.cxxviii_placed_desc.is_none()
                || info.device_ptr != a.rcx
                || info.dimension != ResourceDimension::Buffer
            {
                continue;
            }

            // PHOENIX_V83: a buffer view whose `extension` word is nonzero
            // names a window inside a live placed buffer, exactly like the
            // extension-zero form. The boot flow was measured creating the
            // same 32-element R32 raw view twice: base 0x1d1d34de20 with
            // extension 0 (which resolved to a placed buffer handle) and base
            // 0x1d1d36de20 with extension 0x3ff, 0x20000 bytes further into
            // the same allocation. Requiring the view base to equal the
            // resource base refused the second one with "no matching live
            // placed buffer" while the span was live and readable. Resolve
            // every buffer view by bounded relative offset instead: the
            // window has to lie inside the placed buffer's capacity, which is
            // a real bound and not an assumption about the extension word.
            let capacity = info.width.min(info.bytes as u64);
            if let Some(relative) =
                clxxvi_buffer_relative_offset(parent_base, capacity, base, width, offset, bytes)
            {
                if candidate.is_some() {
                    return Err("ambiguous placed buffer");
                }
                candidate = Some((obj.handle, relative));
            }
        }

        // Address-backed raw views with extension zero use the same bounded
        // non-owning allocation provenance as the existing R16 path.
        if (typed || read32(&view_desc, 36) == 0)
            && candidate.is_none()
            && std::env::var_os("XENORA_CLXXVII_ADDRESS_SRV").is_some_and(|v| v == "1")
        {
            described_end.ok_or("described buffer overflow")?;

            // Do not reinterpret another live resource as an
            // independent sparse-memory descriptor.
            if overlaps_resource {
                return Err("sparse view overlaps existing resource");
            }

            let (allocation_base, allocation_size) = m
                .clxxvii_sparse_backing(base, width)
                .ok_or("no readable sparse allocation backing")?;

            let address = base
                .checked_add(offset)
                .ok_or("typed view address overflow")?;

            let device_handle = device.ok_or("invalid sparse view device")?.handle;

            let mut graphics = state.graphics.lock().unwrap();
            if typed {
                graphics
                    .create_sparse_typed_srv(
                        device_handle,
                        view_format,
                        allocation_base,
                        allocation_size,
                        address,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "sparse typed buffer descriptor rejected")?;
            } else {
                graphics
                    .phoenix_v3_create_sparse_raw_srv(
                        device_handle,
                        allocation_base,
                        allocation_size,
                        address,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "sparse raw descriptor rejected")?;
                if trace {
                    eprintln!(
                        "[PHOENIX-V3-RAW] sparse address={address:#x} count={count} bytes={bytes} execution=unsupported"
                    );
                }
            }

            if trace && typed {
                eprintln!(
                    "[CLXXVII] SparseTypedSrv format={view_format} allocation={allocation_base:#x} allocation_size={allocation_size:#x} address={address:#x} count={count} bytes={bytes} slot={slot:?} execution=unsupported"
                );
            }

            return Ok(());
        }

        let (handle, resource_offset) =
            candidate.ok_or_else(|| {

                if trace && typed {
                    let physical =
                        m.cxxviii_is_physical_span(base, width);

                    let writable = usize::try_from(width)
                        .ok()
                        .is_some_and(|n| m.check_write(base, n).is_ok());

                    eprintln!(
                        "[CLXXVI] unresolved typed backing base={base:#x} width={width} physical={physical} writable={writable}"
                    );

                    for obj in o.0.values().filter(|obj| {
                        obj.resource.as_ref().is_some_and(|info| {
                            info.upload.is_some_and(|lo| {
                                lo.checked_add(info.bytes as u64)
                                    .is_some_and(|hi| {
                                        base < hi
                                            && base.checked_add(width)
                                                .is_some_and(|end| end > lo)
                                    })
                            })
                        })
                    }).take(16) {
                        let info = obj.resource.as_ref().unwrap();

                        eprintln!(
                            "[CLXXVI] overlapping resource handle={:?} base={:#x?} width={} bytes={} device={:#x} placed={}",
                            obj.handle,
                            info.upload,
                            info.width,
                            info.bytes,
                            info.device_ptr,
                            obj.cxxviii_placed_desc.is_some(),
                        );
                    }
                }

                "no matching live placed buffer"
            })?;


        if trace && typed {
            eprintln!(
                "[CLXXVI] typed buffer resolved handle={handle:?} base={base:#x} relative_offset={resource_offset} bytes={bytes}"
            );
        } else if trace {
            eprintln!(
                "[CXLIII-BUF] raw buffer resolved handle={handle:?} base={base:#x} relative_offset={resource_offset:#x} count={count} bytes={bytes} ext_word={:#x}",
                read32(&view_desc, 36)
            );
        }

        if !m.cxxviii_is_physical_span(base, width)
            && m.clxxvii_sparse_backing(base, width).is_none()
        {
            return Err("placed buffer backing is no longer valid");
        }

        {
            let mut graphics = state.graphics.lock().unwrap();

            if typed {
                graphics
                    .create_typed_buffer_shader_resource_view(
                        handle,
                        view_format,
                        resource_offset,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "typed SRV installation rejected")?;
            } else {
                graphics
                    .create_raw_buffer_shader_resource_view(
                        handle,
                        resource_offset,
                        count,
                        CpuDescriptorHandle(a.r9),
                    )
                    .map_err(|_| "raw SRV installation rejected")?;
            }
        }

        if trace && typed {
            eprintln!(
                "[CLXXV] typed SRV format={view_format} installed base={base:#x} offset={offset} count={count} bytes={bytes} execution=unsupported"
            );
        }

        if trace {
            eprintln!(
                "[CXLIII] RawSrvX base={base:#x} offset={offset} count={count} bytes={bytes} resource={handle:?} slot={slot:?}"
            );
        }

        Ok(())
    })();

    // Publish the encoded record for buffer SRVs installed above
    // (raw/typed/R8 Slot70 branches) into the destination slot's
    // guest memory, mirroring CreateCbv/CreateSrv(texture): the guest
    // plain-store copies it to its bound heap (wr107: memcpy from
    // this dest into heap601 cursor slots). Buffer kinds use the
    // Xenora-private format; texture kinds with a console encoding
    // publish that instead (branches that already wrote keep the
    // same bytes). No-op for shapes with no evidenced encoding.
    if result.is_ok() {
        let slot = {
            let o = objects.lock().unwrap();
            decode_view_heap_slot(&o, state, a.rcx, a.r9)
        };
        write_srv_guest_record(
            state,
            m,
            a.r9,
            slot,
            "PHOENIX-BUF-SRV-RECORD-WRITE",
        );
    }

    if trace && result.is_ok() {
        static SRV_RECORD_TRACE: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        if SRV_RECORD_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 256 {
            let mut record = [0u8; 32];
            let readable = m.read_bytes(a.r9, &mut record).is_ok();
            eprintln!(
                "[PHOENIX-SRV-SOURCE-RECORD] dest={:#x} readable={readable} record={record:02x?}",
                a.r9
            );
        }
    }

    // A refused raw SRV traps the session, so the reason is evidence, not
    // noise: print it (with the descriptor words the admission read) on every
    // failure even when the verbose descriptor trace is off.
    if trace || result.is_err() {
        eprintln!(
            "[CXLIII] Slot70 resource_desc={:#x} view_desc={:#x} dest={:#x} result={result:?}",
            a.rdx, a.r8, a.r9
        );
        if result.is_err() {
            let mut res = [0u8; 52];
            let mut view = [0u8; 48];
            let res_ok = m.read_bytes(a.rdx, &mut res).is_ok();
            let view_ok = m.read_bytes(a.r8, &mut view).is_ok();
            eprintln!(
                "[CXLIII-REJECT] resource_readable={res_ok} view_readable={view_ok} res={:08x?} view={:08x?}",
                (0..13)
                    .map(|i| read32(&res, i * 4))
                    .collect::<Vec<_>>(),
                (0..12)
                    .map(|i| read32(&view, i * 4))
                    .collect::<Vec<_>>()
            );
        }
    }

    result.map_err(|_| FAULT)?;
    Ok(0)
}

fn resolve_upload_buffer(
    o: &Objects,
    device: u64,
    va: u64,
    size: usize,
) -> Option<(GraphicsHandle, usize)> {
    if let Some(hit) = resolve_upload_buffer_cache_probe(o, device, va, size) {
        return Some(hit);
    }
    let found = o.0.iter().find_map(|(&ptr, res)| {
        let info = res.resource.as_ref()?;
        let base = info.upload?;
        let off = usize::try_from(va.checked_sub(base)?).ok()?;
        (info.device_ptr == device
            && info.dimension == ResourceDimension::Buffer
            && off.checked_add(size).is_some_and(|end| end <= info.bytes))
        .then_some((ptr, res.handle, off, base, info.bytes))
    });
    let (ptr, handle, off, upload, bytes) = found?;
    resolve_upload_buffer_cache_store(UploadBufferCache {
        device,
        va,
        size,
        ptr,
        handle,
        upload,
        bytes,
    });
    Some((handle, off))
}

/// Why resolving a vertex-buffer view range to a live resource failed. The
/// caller logs the variant with the view fields so a reject names whether
/// the range had no loader-side backing, fell outside the containing
/// buffer, or landed on a same-device resource that is not a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VertexBufferResolveError {
    /// No same-device resource backing span contains any part of the range.
    NoBackingContainsRange,
    /// A same-device buffer backing contains the start address, but
    /// `[addr, addr + size)` runs past its end.
    RangeOutsideBuffer,
    /// A same-device non-buffer resource backing contains the whole range;
    /// a vertex-buffer view must name a buffer.
    WrongDimension(ResourceDimension),
}

/// Resolve one `D3D12_VERTEX_BUFFER_VIEW` range `[addr, addr + size)` to a
/// live same-device buffer resource and its byte offset, returning the
/// backing kind that matched (`"upload"`, `"placed"` or `"guest_backing"`).
///
/// Backing spans are the loader-side guest addresses recorded on the
/// resource object: the `upload` base (upload-heap buffers and placed
/// linear buffers, whose creation path stores the placement base there)
/// and the CLXVI guest backing bound after committed-resource creation.
/// A view is admitted only when the whole range lies inside one span,
/// mirroring `resolve_upload_buffer`; the first containing buffer in
/// object order wins. Placed texture resources record no loader-side base
/// in `ResourceInfo`, so they can never match here and are not guessed at.
fn resolve_vertex_buffer_view(
    o: &Objects,
    device: u64,
    addr: u64,
    size: usize,
) -> Result<(GraphicsHandle, usize, &'static str), VertexBufferResolveError> {
    if let Some(hit) = resolve_vertex_buffer_view_cache_probe(o, device, addr, size) {
        return Ok(hit);
    }
    let mut wrong_dimension: Option<ResourceDimension> = None;
    let mut range_outside_buffer = false;
    for (&ptr, obj) in o.0.iter() {
        let Some(info) = obj.resource.as_ref() else {
            continue;
        };
        if info.device_ptr != device {
            continue;
        }
        let mut backings: [(Option<u64>, usize, &'static str); 2] = [
            (
                info.upload,
                info.bytes,
                if obj.cxxviii_placed_desc.is_some() {
                    "placed"
                } else {
                    "upload"
                },
            ),
            (None, 0, "guest_backing"),
        ];
        if let Some((base, bytes)) = obj.clxvi_backing {
            // The CLXVI span is the aligned allocation size; intersect it
            // with the resource length so a view cannot run past the
            // resource into allocation padding.
            let span = usize::try_from(bytes.min(info.bytes as u64)).unwrap_or(usize::MAX);
            backings[1] = (Some(base), span, "guest_backing");
        }
        for (backing, &(base, span, kind)) in backings.iter().enumerate() {
            let Some(base) = base else {
                continue;
            };
            let Some(offset64) = addr.checked_sub(base) else {
                continue;
            };
            let Ok(offset) = usize::try_from(offset64) else {
                continue;
            };
            let Some(end) = offset.checked_add(size) else {
                continue;
            };
            if info.dimension != ResourceDimension::Buffer {
                if end <= span && wrong_dimension.is_none() {
                    wrong_dimension = Some(info.dimension);
                }
                continue;
            }
            if end <= span {
                resolve_vertex_buffer_view_cache_store(VertexBufferCache {
                    device,
                    addr,
                    size,
                    ptr,
                    handle: obj.handle,
                    bytes: info.bytes,
                    upload: info.upload,
                    placed: obj.cxxviii_placed_desc.is_some(),
                    guest_backing: obj.clxvi_backing,
                    backing,
                    kind,
                });
                return Ok((obj.handle, offset, kind));
            }
            if offset < span {
                range_outside_buffer = true;
            }
        }
    }
    if let Some(dimension) = wrong_dimension {
        return Err(VertexBufferResolveError::WrongDimension(dimension));
    }
    if range_outside_buffer {
        return Err(VertexBufferResolveError::RangeOutsideBuffer);
    }
    Err(VertexBufferResolveError::NoBackingContainsRange)
}
/// Publish the encoded console SRV record for a just-created
/// descriptor into guest memory at its destination slot address,
/// mirroring the CreateCbv record write in `rtv_method.rs`: on the
/// console the driver writes the hardware record into the heap slot,
/// and titles transport it to their bound heap with a plain-store
/// copy from that address. Only descriptors with a parser-proven
/// encoding publish anything (`descriptor_guest_record` in
/// handles.rs returns `None` for every other shape — raw/typed
/// buffer SRVs, placed-resource SRVs, non-RGBA8 or nonzero-level
/// views — so no layout is ever fabricated here). A write failure
/// keeps the successful host-slot creation and logs loudly instead
/// of faulting the guest call.
fn write_srv_guest_record(
    state: &ServicesState,
    m: &mut GuestMemory,
    dest: u64,
    slot: Option<(GraphicsHandle, u32)>,
    label: &'static str,
) {
    let record = {
        let graphics = state.graphics.lock().unwrap();
        graphics.descriptor_guest_record(CpuDescriptorHandle(dest))
    };
    if let Some((addr, record)) = record {
        if let Err(e) = m.write_bytes(addr, &record) {
            eprintln!(
                "[{label}] dest={dest:#x} slot={slot:?} err={e:?}"
            );
        }
    }
}

fn decode_view_heap_slot(
    o: &Objects,
    state: &ServicesState,
    device: u64,
    cpu_addr: u64,
) -> Option<(GraphicsHandle, u32)> {
    let (handle, index, capacity_slots) = {
        let graphics = state.graphics.lock().ok()?;
        let (handle, index) = graphics.decode_cpu_descriptor_handle(cpu_addr)?;
        let capacity_slots = graphics.descriptor_heap_info(handle).ok()?.1;
        (handle, index, capacity_slots)
    };
    // `decode_cpu_descriptor_handle` already bounds `index` to the heap, but
    // re-validate the byte window explicitly before callers use the slot: a
    // slot whose `[index * increment, +increment)` window exceeds the heap
    // span is rejected with a descriptor-window diagnostic instead of being
    // trusted.
    let increment = u64::from(crate::graphics::DESCRIPTOR_HANDLE_INCREMENT);
    let offset = u64::from(index).checked_mul(increment)?;
    let capacity = u64::from(capacity_slots).checked_mul(increment)?;
    if descriptor_window_overread(
        u64::from(handle.id),
        u64::from(index),
        offset,
        increment,
        capacity,
    ) {
        return None;
    }
    // The graphics decode and descriptor-window check above re-run on
    // every call; the cache only replaces the linear ViewHeap scan.
    if let Some(hit) = decode_view_heap_slot_cache_probe(o, device, handle, index) {
        return Some(hit);
    }
    let heap_ptr = o.0.iter().find_map(|(&ptr, obj)| {
        (obj.kind == Kind::ViewHeap && obj.parent == Some(device) && obj.handle == handle)
            .then_some(ptr)
    })?;
    decode_view_heap_slot_cache_store(ViewHeapSlotCache {
        device,
        heap_ptr,
        heap_handle: handle,
    });
    Some((handle, index))
}

/// Number of defined 32-bit words in the active `D3D12_UNORDERED_ACCESS_VIEW_DESC`
/// union member, or `None` for an undocumented dimension. The values come from
/// the documented `D3D12_*_UAV` structures, not from a guessed padded size.
fn uav_union_words(dimension: u32) -> Option<usize> {
    Some(match dimension {
        1 => 7, // D3D12_BUFFER_UAV: FirstElement(2), NumElements, Stride, CounterOffset(2), Flags
        2 => 1, // D3D12_TEX1D_UAV: MipSlice
        3 => 3, // D3D12_TEX1D_ARRAY_UAV: MipSlice, FirstArraySlice, ArraySize
        4 => 2, // D3D12_TEX2D_UAV: MipSlice, PlaneSlice
        5 => 4, // D3D12_TEX2D_ARRAY_UAV: MipSlice, FirstArraySlice, ArraySize, PlaneSlice
        6 => 1, // D3D12_TEX2DMS_UAV: UnusedField_NothingToDefine
        7 => 2, // D3D12_TEX2DMS_ARRAY_UAV: FirstArraySlice, ArraySize
        8 => 3, // D3D12_TEX3D_UAV: MipSlice, FirstWSlice, WSize
        _ => return None,
    })
}

/// Read a UAV description bounded to the words its dimension actually defines.
/// `fields[0]` is the format, `fields[1]` the dimension, and the rest hold the
/// active union member; undefined union words stay zero and are never read from
/// guest memory.
fn read_uav_fields(m: &GuestMemory, addr: u64, dimension: u32) -> Result<[u32; 9], ExitReason> {
    let mut fields = [0u32; 9];
    // An undocumented dimension defines no union window: reading only the
    // header and zero-filling the rest would silently invent a zero union.
    let words = uav_union_words(dimension)
        .ok_or(ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
    let count = 2usize
        .checked_add(words)
        .ok_or(ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
    let need = count
        .checked_mul(4)
        .ok_or(ExitReason::MemoryFault(crate::memory::MemoryError::Overflow))?;
    let mut raw = [0u8; 8 + 7 * 4];
    m.read_bytes(addr, &mut raw[..need])
        .map_err(ExitReason::MemoryFault)?;
    for (index, field) in fields.iter_mut().enumerate().take(count) {
        *field = read32(&raw, index * 4);
    }
    Ok(fields)
}

/// The experimental zero-filled null UAV policy.
///
/// A NULL resource UAV is a null descriptor whose reads return zero and whose
/// writes are discarded. The observed guest fills the description with the
/// `R32_UINT` format and leaves every defined union word zero, including a
/// `BUFFER` view. Only the words the dimension defines are compared, so stale
/// bytes beyond the active union member cannot reject an otherwise valid null
/// descriptor. This remains an explicit Xenora compatibility experiment, not a
/// verified Xbox ABI, and it never applies to a non-NULL resource.
fn experimental_zero_filled_null_uav(
    enabled: bool,
    format: u32,
    dimension: u32,
    fields: &[u32; 9],
) -> bool {
    enabled
        && format == 42
        && matches!(dimension, 1..=8)
        && uav_union_words(dimension)
            .is_some_and(|words| fields[2..2 + words].iter().all(|&word| word == 0))
}

/// Decode and validate the destination of a UAV creation. The handle must land
/// on a slot boundary inside a `CBV_SRV_UAV` heap owned by this device.
fn decode_uav_destination(
    o: &Objects,
    state: &ServicesState,
    device: u64,
    cpu_addr: u64,
) -> Result<(GraphicsHandle, u32), &'static str> {
    let slot = decode_view_heap_slot(o, state, device, cpu_addr)
        .ok_or("destination is not a slot in this device's view heap")?;
    let heap_type = state
        .graphics
        .lock()
        .map_err(|_| "graphics lock unavailable")?
        .descriptor_heap_info(slot.0)
        .map_err(|_| "destination heap is unknown")?
        .0;
    if heap_type != 0 {
        return Err("destination heap is not CBV/SRV/UAV");
    }
    Ok(slot)
}

/// Desktop Win64 uses a 16-byte SRV header. The older 12-byte experimental
/// encoding remains available only by explicit opt-in.
// Phoenix CXXXVI/CXXXIX: experimental zero-filled null SRV views.
//
// D3D12 treats a NULL resource as a null descriptor whose shader loads read
// zero. The desktop debug layer accepts an all-zero union for a null view,
// while a non-null resource with a zero mip count remains invalid. Xenora keeps
// that strict split: the zero union is admitted only when the resource is NULL,
// only for the observed `R32_UINT` format and default component mapping, and
// only behind an explicit opt-in. This is a Xenora compatibility experiment,
// not a verified Xbox ABI.
fn experimental_zero_mip_null_srv(
    enabled: bool,
    format: u32,
    dimension: u32,
    mapping: u32,
    union_words: &[u32; 5],
) -> bool {
    enabled
        && format == 42
        && matches!(dimension, 1..=10)
        && mapping == 5768
        && union_words.iter().all(|&word| word == 0)
}

fn srv_dimension_from_d3d12(dimension: u32) -> Option<SrvDimension> {
    Some(match dimension {
        1 => SrvDimension::Buffer,
        2 => SrvDimension::Texture1D,
        3 => SrvDimension::Texture1DArray,
        4 => SrvDimension::Texture2D,
        5 => SrvDimension::Texture2DArray,
        6 => SrvDimension::Texture2DMs,
        7 => SrvDimension::Texture2DMsArray,
        8 => SrvDimension::Texture3D,
        9 => SrvDimension::TextureCube,
        10 => SrvDimension::TextureCubeArray,
        11 => SrvDimension::RaytracingAccelerationStructure,
        _ => return None,
    })
}

fn srv_union_offset(packed_experimental: bool) -> u64 {
    if packed_experimental { 12 } else { 16 }
}

// D3D12 permits the X32_TYPELESS_G8X24_UINT stencil SRV on the second
// plane of an R32G8X24_TYPELESS Texture2D. A typed depth/stencil resource,
// buffer or multisample texture is not this bounded descriptor case.
fn stencil_srv_resource_compatible(
    resource_format: u32,
    dimension: ResourceDimension,
    samples: Option<u32>,
) -> bool {
    resource_format == 19 && dimension == ResourceDimension::Texture2D && samples == Some(1)
}

// Stencil-plane UAV admission (prototype slice): a Texture2D UAV whose
// view format is a stencil-plane format — DXGI 22
// `X32_TYPELESS_G8X24_UINT` (`MipSlice`/`PlaneSlice` 0/1 over the
// R32G8X24_TYPELESS (19) carrier) or DXGI 47 `X24_TYPELESS_G8_UINT`
// (plane 1 over the D24 carrier: typeless 46, or its typed form 45
// `D24_UNORM_S8_UINT`) — over a single-sample Texture2D resource.
// Direct writes through a plain Metal `X32_Stencil8` view were
// hardware-probed writable (see `stencil_uav_write_probe_on_hardware`
// in xenora-metal), so no R8Uint twin is created and no barrier sync
// against a twin is needed. Everything else — other formats, plane 0,
// buffers, multisample resources — keeps the existing refusal: an
// error string naming the exact failing leg, never a guessed
// admission. NOTE: the `CreateUav` service arm that must consult this
// helper lives in `rtv_method.rs` (outside this change's file set);
// until that arm is wired, creating such a UAV still installs the
// generic format-less `Descriptor::Uav` and no stencil write reaches
// the Metal slice above.
fn stencil_uav_admission(
    view_format: u32,
    plane_slice: u32,
    resource_format: u32,
    dimension: ResourceDimension,
    samples: Option<u32>,
) -> Result<(), &'static str> {
    let carrier_ok = match view_format {
        22 => resource_format == 19,
        47 => resource_format == 46 || resource_format == 45,
        _ => {
            return Err(
                "stencil UAV requires a stencil-plane view format (DXGI 22 or 47)",
            )
        }
    };
    if plane_slice != 1 {
        return Err("stencil UAV requires plane slice 1 (the stencil plane)");
    }
    if dimension != ResourceDimension::Texture2D {
        return Err("stencil UAV requires a Texture2D resource");
    }
    if samples != Some(1) {
        return Err("stencil UAV requires a single-sample resource");
    }
    if !carrier_ok {
        return Err(
            "stencil UAV carrier format does not match the stencil-plane view format",
        );
    }
    Ok(())
}

// V77-D P0 (maintainer PE run, phoenix-v76-after-3098.log): the second
// CreateDsv on the single-sample R32G8X24_TYPELESS placed depth resource
// faulted the guest after its plane-one stencil SRV succeeded. The V36.8
// attachment branch admitted only format 20 with every remaining
// descriptor word zero.
//
// Reviewed against Microsoft's public D3D12/DXGI specifications
// (DXGI_FORMAT in dxgiformat.h via Microsoft Learn; D3D12_DSV_FLAGS;
// ID3D12Device::CreateDepthStencilView and D3D12_DEPTH_STENCIL_VIEW_DESC
// remarks):
// - A DSV cannot use a typeless format. DXGI_FORMAT_R32G8X24_TYPELESS is
//   19, DXGI_FORMAT_D32_FLOAT_S8X24_UINT is 20,
//   DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS is 21 (typeless: SRV only),
//   DXGI_FORMAT_X32_TYPELESS_G8X24_UINT is 22 (typeless: SRV only), and
//   DXGI_FORMAT_D32_FLOAT is 40.
// - Valid DSV formats are typed depth formats only: D16_UNORM,
//   D24_UNORM_S8_UINT, D32_FLOAT, D32_FLOAT_S8X24_UINT (and UNKNOWN,
//   which inherits a non-typeless resource format — not applicable to
//   this typeless resource). For an R32G8X24_TYPELESS Texture2D the
//   compatible typed DSV formats are therefore 20 (depth+stencil) and
//   40 (depth only).
// - Flags combine D3D12_DSV_FLAG_READ_ONLY_DEPTH (1) and
//   READ_ONLY_STENCIL (2). The stencil read-only bit is meaningless on a
//   format with no stencil plane (40) and is rejected there.
// - ViewDimension Texture2D (3) selects the TEX2D union member, whose
//   only defined word is MipSlice; it must be inside the resource.
//
// Acceptance here is descriptor validation only. The recorded
// DsvViewMeta preserves format/flags/mip-slice identity per slot (see
// RtvInfo::dsv_views); a mip slice other than 0 or a read-only view is
// recorded, not silently treated as the default view, and execution
// paths that cannot honor it refuse explicitly.
fn v368_typeless_dsv_view_accepted(
    format: u32,
    dimension: u32,
    flags: u32,
    mip_slice: u32,
    mip_levels: u32,
) -> bool {
    let depth_only = format == 40; // DXGI_FORMAT_D32_FLOAT (no stencil)
    (format == 20 || depth_only)
        && dimension == 3
        && flags & !3 == 0
        && !(flags & 2 != 0 && depth_only)
        && mip_slice < mip_levels.max(1)
}

fn read_srv_fields(
    memory: &GuestMemory,
    address: u64,
    dimension: u32,
    packed_experimental: bool,
) -> Result<[u32; 5], &'static str> {
    // Exact union sizes from the documented D3D12_SHADER_RESOURCE_VIEW_DESC
    // layout. Words past the declared union stay zero so the caller can verify
    // every field that the dimension actually defines.
    // Buffer SRV: UINT64 FirstElement, NumElements, StructureByteStride, Flags.
    let len = match (dimension, packed_experimental) {
        (1, _) => 20,
        (2, _) => 12,      // Texture1D
        (3, true) => 16,   // Experimental packed Texture2D
        (3, false) => 16,  // Texture1DArray
        (4, false) => 16,  // Texture2D
        (5, false) => 20,  // Texture2DArray (incl. PlaneSlice)
        (6, false) => 4,   // Texture2DMS
        (7, false) => 8,   // Texture2DMSArray
        (8, false) => 8,   // Texture3D
        (9, false) => 8,   // TextureCube
        (10, false) => 16, // TextureCubeArray
        (11, false) => 8,  // Raytracing acceleration structure (UINT64)
        _ => return Err("unsupported SRV dimension"),
    };
    let start = address
        .checked_add(srv_union_offset(packed_experimental))
        .ok_or("SRV description address overflow")?;
    let mut raw = [0u8; 24];
    memory
        .read_bytes(start, &mut raw[..len])
        .map_err(|_| "unreadable SRV dimension fields")?;
    Ok(std::array::from_fn(|i| read32(&raw, i * 4)))
}
fn list_device(o: &Objects, ptr: u64) -> Option<u64> {
    let list = o.0.get(&ptr).filter(|x| x.kind == Kind::List)?;
    o.0.get(&list.parent?)
        .filter(|x| x.kind == Kind::Allocator)?
        .parent
}

#[cfg(test)]
mod descriptor_window_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn descriptor_window_overread_rejects_past_span_end() {
        // In-bounds windows, including one ending exactly at the span end.
        assert!(!descriptor_window_overread(7, 0, 0, 32, 64));
        assert!(!descriptor_window_overread(7, 1, 32, 32, 64));
        assert!(!descriptor_window_overread(7, 2, 64, 0, 64));
        // Windows starting at or past the end, or straddling it.
        assert!(descriptor_window_overread(7, 2, 64, 32, 64));
        assert!(descriptor_window_overread(7, 1, 48, 32, 64));
        assert!(descriptor_window_overread(7, 9, 288, 32, 64));
        // Offset + need wraparound is an overread, never a small in-bounds end.
        assert!(descriptor_window_overread(7, 0, u64::MAX, 32, u64::MAX));
        assert!(descriptor_window_overread(7, 0, u64::MAX - 16, 32, u64::MAX));
    }

    #[test]
    fn descriptor_window_read_uav_fields_rejects_unknown_dimension() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x21000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&42u32.to_le_bytes());
        desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        memory.write_bytes(0x21000, &desc).unwrap();
        assert!(read_uav_fields(&memory, 0x21000, 4).is_ok());
        // Undocumented dimensions define no union window; the reader must
        // reject instead of zero-filling fields it never read.
        assert!(read_uav_fields(&memory, 0x21000, 0).is_err());
        assert!(read_uav_fields(&memory, 0x21000, 9).is_err());
    }

    #[test]
    fn stencil_uav_admission_accepts_only_plane_one_typeless_ds() {
        let tex2d = ResourceDimension::Texture2D;
        // DXGI 22 over its R32G8X24_TYPELESS (19) carrier, plane 1.
        assert!(stencil_uav_admission(22, 1, 19, tex2d, Some(1)).is_ok());
        // DXGI 47 over the D24 carriers (typeless 46 / typed 45), plane 1.
        assert!(stencil_uav_admission(47, 1, 46, tex2d, Some(1)).is_ok());
        assert!(stencil_uav_admission(47, 1, 45, tex2d, Some(1)).is_ok());
        // Every other leg refuses by name.
        for (view, plane, carrier, dim, samples) in [
            (22, 0, 19, tex2d, Some(1)),                          // depth plane
            (22, 1, 20, tex2d, Some(1)),                          // typed carrier for 22
            (47, 1, 19, tex2d, Some(1)),                          // mismatched carrier
            (28, 1, 19, tex2d, Some(1)),                          // colour format
            (22, 1, 19, ResourceDimension::Buffer, Some(1)),      // buffer
            (22, 1, 19, tex2d, Some(4)),                          // multisample
            (22, 1, 19, tex2d, None),                             // unknown samples
        ] {
            assert!(
                stencil_uav_admission(view, plane, carrier, dim, samples).is_err(),
                "view={view} plane={plane} carrier={carrier} dim={dim:?} samples={samples:?} must refuse"
            );
        }
    }
}

#[cfg(test)]
mod view_resolve_cache_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    fn add_object(
        memory: &mut GuestMemory,
        objects: &mut Objects,
        kind: Kind,
        handle: GraphicsHandle,
        parent: Option<u64>,
    ) -> u64 {
        allocate(memory, objects, kind, handle, parent, &[0u64; 2])
            .unwrap()
            .unwrap()
    }

    fn buffer_info(device: u64, upload: Option<u64>, bytes: usize) -> ResourceInfo {
        ResourceInfo {
            bytes,
            upload,
            dimension: ResourceDimension::Buffer,
            width: bytes as u64,
            height: 1,
            mip_levels: 1,
            format: 0,
            initial_state: 0,
            flags: 0,
            device_ptr: device,
            maps: 0,
        }
    }

    #[test]
    fn raw_srv_upload_overlaps_excludes_touching_edges_and_blocks_overflow() {
        assert!(!raw_srv_upload_overlaps(64, 64, 128, 160));
        assert!(!raw_srv_upload_overlaps(160, 64, 128, 160));
        assert!(raw_srv_upload_overlaps(65, 64, 128, 160));
        assert!(raw_srv_upload_overlaps(159, 64, 128, 160));
        assert!(raw_srv_upload_overlaps(u64::MAX, 64, 128, 160));
    }

    #[test]
    fn raw_srv_resources_visit_each_live_resource_once() {
        let mut memory = GuestMemory::new();
        let mut objects = Objects::default();
        let mut expected = Vec::new();
        for id in 1..=32 {
            let handle = GraphicsHandle::from_u64(0x1_0000 + id);
            let ptr = add_object(&mut memory, &mut objects, Kind::Resource, handle, None);
            if id % 3 != 0 {
                objects.0.get_mut(&ptr).unwrap().resource = Some(buffer_info(1, None, 64));
                expected.push(handle.id);
            }
            let mut ids: Vec<_> = raw_srv_resources(&objects)
                .map(|(obj, _)| obj.handle.id)
                .collect();
            ids.sort_unstable();
            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn raw_srv_structured_conflict_tracks_live_overlaps() {
        let mut memory = GuestMemory::new();
        let mut objects = Objects::default();
        let mut insert = |objects: &mut Objects, id, device, base| {
            let handle = GraphicsHandle::from_u64(id);
            let ptr = add_object(&mut memory, objects, Kind::Resource, handle, None);
            objects.0.get_mut(&ptr).unwrap().resource = Some(buffer_info(device, Some(base), 64));
            ptr
        };
        insert(&mut objects, 0x1_0001, 1, 100);
        let conflicts = |o: &Objects| raw_srv_structured_conflict(o, 1, 110, 150);
        assert!(!conflicts(&objects));
        let other = insert(&mut objects, 0x1_0002, 2, 100);
        assert!(conflicts(&objects));
        objects.0.remove(&other);
        assert!(!conflicts(&objects));
        let partial = insert(&mut objects, 0x1_0003, 1, 149);
        assert!(conflicts(&objects));
        let info = objects
            .0
            .get_mut(&partial)
            .unwrap()
            .resource
            .as_mut()
            .unwrap();
        info.upload = Some(150);
        assert!(!conflicts(&objects));
        insert(&mut objects, 0x1_0004, 1, u64::MAX);
        assert!(conflicts(&objects));
    }

    fn rtv_info(base: u64, slots: usize) -> RtvInfo {
        RtvInfo {
            heap_type: 2,
            base,
            slots: vec![None; slots],
            // RTV heaps carry no DSV metadata.
            dsv_views: Vec::new(),
        }
    }

    #[test]
    fn rtv_slot_cache_never_returns_released_or_mutated_heap() {
        let mut memory = GuestMemory::new();
        let mut objects = Objects::default();
        let base = 0x10_0000u64;
        let heap_ptr = add_object(
            &mut memory,
            &mut objects,
            Kind::RtvHeap,
            GraphicsHandle::NULL,
            None,
        );
        objects.0.get_mut(&heap_ptr).unwrap().rtv = Some(rtv_info(base, 4));
        assert_eq!(
            rtv_slot(&objects, base + 2 * RTV_INCREMENT),
            Some((heap_ptr, 2))
        );
        // Second call is served by the validated cache entry.
        assert_eq!(
            rtv_slot(&objects, base + 2 * RTV_INCREMENT),
            Some((heap_ptr, 2))
        );

        // Released heap: the cached pointer no longer resolves.
        objects.0.remove(&heap_ptr);
        assert_eq!(rtv_slot(&objects, base + 2 * RTV_INCREMENT), None);

        // A different heap (possibly reusing the released pointer)
        // must not satisfy the cached token.
        let base2 = base + 0x8000;
        let heap2 = add_object(
            &mut memory,
            &mut objects,
            Kind::RtvHeap,
            GraphicsHandle::NULL,
            None,
        );
        objects.0.get_mut(&heap2).unwrap().rtv = Some(rtv_info(base2, 4));
        assert_eq!(rtv_slot(&objects, base + 2 * RTV_INCREMENT), None);
        assert_eq!(rtv_slot(&objects, base2 + RTV_INCREMENT), Some((heap2, 1)));
        assert_eq!(rtv_slot(&objects, base2 + RTV_INCREMENT), Some((heap2, 1)));

        // In-place base mutation invalidates the cached entry.
        objects
            .0
            .get_mut(&heap2)
            .unwrap()
            .rtv
            .as_mut()
            .unwrap()
            .base = 0x90_0000;
        assert_eq!(rtv_slot(&objects, base2 + RTV_INCREMENT), None);

        // Shrinking the slot vec invalidates by length, and the scan
        // still resolves the surviving slot.
        let heap = objects.0.get_mut(&heap2).unwrap().rtv.as_mut().unwrap();
        heap.base = base2;
        heap.slots.resize(1, None);
        assert_eq!(rtv_slot(&objects, base2 + 2 * RTV_INCREMENT), None);
        assert_eq!(rtv_slot(&objects, base2), Some((heap2, 0)));
    }

    #[test]
    fn resolve_upload_buffer_cache_revalidates_handle_and_backing() {
        let mut memory = GuestMemory::new();
        let mut objects = Objects::default();
        let device = 0xD000u64;
        let handle_a = GraphicsHandle::from_u64(0x1_0001);
        let ptr_a = add_object(&mut memory, &mut objects, Kind::Resource, handle_a, None);
        objects.0.get_mut(&ptr_a).unwrap().resource =
            Some(buffer_info(device, Some(0x40_000), 4096));
        assert_eq!(
            resolve_upload_buffer(&objects, device, 0x40_100, 200),
            Some((handle_a, 256))
        );
        assert_eq!(
            resolve_upload_buffer(&objects, device, 0x40_100, 200),
            Some((handle_a, 256))
        );

        objects.0.remove(&ptr_a);
        assert_eq!(resolve_upload_buffer(&objects, device, 0x40_100, 200), None);

        // A replacement resource (possibly at the released pointer)
        // with a new handle and backing must not answer the old key.
        let handle_b = GraphicsHandle::from_u64(0x1_0002);
        let ptr_b = add_object(&mut memory, &mut objects, Kind::Resource, handle_b, None);
        objects.0.get_mut(&ptr_b).unwrap().resource =
            Some(buffer_info(device, Some(0x50_000), 4096));
        assert_eq!(resolve_upload_buffer(&objects, device, 0x40_100, 200), None);
        assert_eq!(
            resolve_upload_buffer(&objects, device, 0x50_100, 200),
            Some((handle_b, 256))
        );
        assert_eq!(
            resolve_upload_buffer(&objects, device, 0x50_100, 200),
            Some((handle_b, 256))
        );

        // Shrinking the backing invalidates the cached size.
        objects
            .0
            .get_mut(&ptr_b)
            .unwrap()
            .resource
            .as_mut()
            .unwrap()
            .bytes = 150;
        assert_eq!(resolve_upload_buffer(&objects, device, 0x50_100, 200), None);
        assert_eq!(
            resolve_upload_buffer(&objects, device, 0x50_000, 100),
            Some((handle_b, 0))
        );
    }

    #[test]
    fn resolve_vertex_buffer_view_cache_revalidates_backing_kind() {
        let mut memory = GuestMemory::new();
        let mut objects = Objects::default();
        let device = 0xD000u64;
        let handle = GraphicsHandle::from_u64(0x1_0003);
        let ptr = add_object(&mut memory, &mut objects, Kind::Resource, handle, None);
        objects.0.get_mut(&ptr).unwrap().resource = Some(buffer_info(device, Some(0x80_000), 8192));
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Ok((handle, 512, "upload"))
        );
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Ok((handle, 512, "upload"))
        );

        // The same address is now reachable only through the CLXVI
        // guest backing; the cached upload entry must miss.
        {
            let obj = objects.0.get_mut(&ptr).unwrap();
            obj.resource.as_mut().unwrap().upload = None;
            obj.clxvi_backing = Some((0x80_000, 8192));
        }
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Ok((handle, 512, "guest_backing"))
        );
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Ok((handle, 512, "guest_backing"))
        );

        // Shrinking the guest span past the range end must refuse
        // through the scan, not through the stale cache entry.
        objects.0.get_mut(&ptr).unwrap().clxvi_backing = Some((0x80_000, 600));
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Err(VertexBufferResolveError::RangeOutsideBuffer)
        );

        objects.0.remove(&ptr);
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0x80_200, 1000),
            Err(VertexBufferResolveError::NoBackingContainsRange)
        );

        // The placed/upload kind is part of the validated identity.
        let handle2 = GraphicsHandle::from_u64(0x1_0004);
        let ptr2 = add_object(&mut memory, &mut objects, Kind::Resource, handle2, None);
        {
            let obj = objects.0.get_mut(&ptr2).unwrap();
            obj.resource = Some(buffer_info(device, Some(0xA0_000), 4096));
            obj.cxxviii_placed_desc = Some([0u8; 64]);
        }
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0xA0_100, 100),
            Ok((handle2, 256, "placed"))
        );
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0xA0_100, 100),
            Ok((handle2, 256, "placed"))
        );
        objects.0.get_mut(&ptr2).unwrap().cxxviii_placed_desc = None;
        assert_eq!(
            resolve_vertex_buffer_view(&objects, device, 0xA0_100, 100),
            Ok((handle2, 256, "upload"))
        );
    }

    #[test]
    fn decode_view_heap_slot_cache_revalidates_object() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut memory = GuestMemory::new();
        for region in [0x8000u64, 0x10000, 0x22000] {
            memory
                .map_region(region, 4096, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory.write_bytes(0x10040, &RTV_HEAP).unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut memory, &DEVICE, 0x10100).unwrap(),
            0
        );
        let device = memory.read_u64(0x10100).unwrap();
        let args = Win64Args {
            rcx: device,
            rdx: 0x10200,
            r8: 0x10040,
            r9: 0x10108,
            rsp: 0x8000,
        };
        let mut desc = [0u8; 32];
        desc[4..8].copy_from_slice(&64u32.to_le_bytes());
        desc[8..12].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&0x22000u64.to_le_bytes());
        desc[24..32].copy_from_slice(&2048u64.to_le_bytes());
        memory.write_bytes(args.rdx, &desc).unwrap();
        assert_eq!(
            new_rtv_heap_inner(
                &state,
                &objects,
                &[0u64; 11],
                &args,
                &mut memory,
                HeapLayout::Extended32
            )
            .unwrap(),
            0
        );
        let heap_ptr = memory.read_u64(args.r9).unwrap();
        let cpu_addr = 0x22000 + 2 * 32;
        let first =
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr).unwrap();
        assert_eq!(first.1, 2);
        assert_eq!(
            decode_view_heap_slot_cache_probe(&objects.lock().unwrap(), device, first.0, 3),
            Some((first.0, 3))
        );
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr + 32),
            Some((first.0, 3))
        );
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, 0x22000 + 64 * 32),
            None
        );
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr),
            Some(first)
        );

        // Object removed while the graphics heap stays live: the
        // cached pointer must miss and the scan must refuse.
        let mut obj = objects.lock().unwrap().0.remove(&heap_ptr).unwrap();
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr),
            None
        );
        obj.parent = Some(0xDEAD);
        objects.lock().unwrap().0.insert(heap_ptr, obj);
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr),
            None
        );

        let mut obj = objects.lock().unwrap().0.remove(&heap_ptr).unwrap();
        obj.parent = Some(device);
        objects.lock().unwrap().0.insert(heap_ptr, obj);
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr),
            Some(first)
        );

        let mut obj = objects.lock().unwrap().0.remove(&heap_ptr).unwrap();
        obj.handle = GraphicsHandle::from_u64(0xBEEF);
        objects.lock().unwrap().0.insert(heap_ptr, obj);
        assert_eq!(
            decode_view_heap_slot(&objects.lock().unwrap(), &state, device, cpu_addr),
            None
        );
    }
}

#[cfg(test)]
mod typed_srv_format_tests {
    use super::*;

    #[test]
    fn address_2d_metadata_keeps_channel_identity() {
        for (dxgi, typed, bytes) in [
            (56, TextureFormat::R16Unorm, 30),
            (2, TextureFormat::Rgba32Float, 240),
        ] {
            assert_eq!(texture_srv_route(dxgi, false), Some(TextureSrvRoute::TypedMetadata(typed)));
            assert_eq!(texture_srv_route(dxgi, true), None);
            assert_eq!(typed_mip_span(typed, 3, 5, 0, 1), Some((0, bytes)));
        }
    }

    /// Every format the sweep observed on the V9 branch: the five the
    /// TextureFormat table names keep typed metadata, and the two
    /// B8G8R8A8 forms are refused by name - never silent, never a
    /// descriptor that can never be sampled.
    #[test]
    fn texture_srv_route_covers_every_observed_format() {
        for (format, expected) in [
            (
                29,
                TextureSrvRoute::TypedMetadata(TextureFormat::Rgba8UnormSrgb),
            ),
            (30, TextureSrvRoute::TypedMetadata(TextureFormat::Rgba8Uint)),
            (41, TextureSrvRoute::TypedMetadata(TextureFormat::R32Float)),
            (42, TextureSrvRoute::TypedMetadata(TextureFormat::R32Uint)),
            (43, TextureSrvRoute::TypedMetadata(TextureFormat::R32Sint)),
            (87, TextureSrvRoute::Refused("B8G8R8A8_UNORM")),
            (91, TextureSrvRoute::Refused("B8G8R8A8_UNORM_SRGB")),
        ] {
            assert_eq!(
                texture_srv_route(format, false),
                Some(expected),
                "format {format} must be named or refused, never silent"
            );
        }
    }

    #[test]
    fn texture_srv_route_keeps_executable_shapes() {
        assert_eq!(
            texture_srv_route(28, false),
            Some(TextureSrvRoute::Executable(TextureFormat::Rgba8Unorm))
        );
        assert_eq!(
            texture_srv_route(61, false),
            Some(TextureSrvRoute::Executable(TextureFormat::R8Unorm))
        );
        // The 1x1x1 volume keeps typed metadata (PHOENIX_NATIVE_BATCH_V10).
        assert_eq!(
            texture_srv_route(28, true),
            Some(TextureSrvRoute::TypedMetadata(TextureFormat::Rgba8Unorm))
        );
        // Formats outside every observed class stay unsupported.
        assert_eq!(texture_srv_route(0, false), None);
        assert_eq!(texture_srv_route(9999, false), None);
    }

    /// Per named format: a 4-byte element, the level table's chain sums,
    /// mip offsets and the 1x1 clamp.
    #[test]
    fn typed_mip_span_uses_the_texture_format_table() {
        for format in [
            TextureFormat::Rgba8UnormSrgb,
            TextureFormat::Rgba8Uint,
            TextureFormat::R32Float,
            TextureFormat::R32Uint,
            TextureFormat::R32Sint,
        ] {
            assert_eq!(
                typed_mip_span(format, 3, 5, 0, 1),
                Some((0, 3 * 5 * 4)),
                "{format:?} single level"
            );
            // 4x4 chain: 64 + 16 + 4 bytes.
            assert_eq!(
                typed_mip_span(format, 4, 4, 0, 3),
                Some((0, 84)),
                "{format:?} chain"
            );
            // Starting at mip 1 skips the 4x4 level.
            assert_eq!(
                typed_mip_span(format, 4, 4, 1, 2),
                Some((64, 20)),
                "{format:?} offset"
            );
            // Past 1x1 the extent clamps instead of underflowing.
            assert_eq!(
                typed_mip_span(format, 1, 1, 0, 2),
                Some((0, 8)),
                "{format:?} clamp"
            );
        }
    }

    #[test]
    fn typed_mip_span_refuses_invalid_ranges() {
        let format = TextureFormat::R32Float;
        assert_eq!(typed_mip_span(format, 0, 4, 0, 1), None);
        assert_eq!(typed_mip_span(format, 4, 0, 0, 1), None);
        assert_eq!(typed_mip_span(format, 4, 4, 0, 0), None);
        // Every level stays inside the 32-bit shift domain.
        assert_eq!(typed_mip_span(format, 4, 4, 31, 2), None);
        assert_eq!(typed_mip_span(format, 4, 4, u32::MAX, 1), None);
    }
}
