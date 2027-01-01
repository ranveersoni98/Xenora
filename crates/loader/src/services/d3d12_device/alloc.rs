fn dxgi_bytes_per_texel(fmt: u32) -> u64 {
    match fmt {
        // R8_TYPELESS..=R8_SINT, A8_UNORM
        60..=65 => 1,
        // R16_TYPELESS..=R16_SINT, R8G8_TYPELESS..=R8G8_SINT, B5G6R5_UNORM, B5G5R5A1_UNORM
        53..=59 | 48..=52 | 85 | 86 => 2,
        // R32G32B32A32_TYPELESS..=R32G32B32A32_SINT
        1..=4 => 16,
        // R32G32B32_TYPELESS..=R32G32B32_SINT
        5..=8 => 12,
        // R16G16B16A16_*, R32G32_*
        9..=18 => 8,
        // Default 4 bytes per texel (RGBA8, R32, D24S8, etc.)
        _ => 4,
    }
}

// AMD AddrLib Gfx10Lib::Block4K_Log2_3d indexed by log2(bytes per texel).
// Allocation metadata only: this does not define intra-block addressing.
fn tiled_volume_allocation(raw: &[u8; 56]) -> Option<(u64, u64)> {
    let [bw, bh, bd] = match read32(raw, 32) {
        62 => [16, 16, 16],
        57 => [8, 16, 16],
        34 | 42 => [8, 16, 8],
        10 => [8, 8, 8],
        _ => return None,
    };
    if read32(raw, 0) != 4
        || !matches!(read64(raw, 8), 0 | 4096)
        || read16(raw, 30) != 1
        || read64(raw, 36) != 1
        || read32(raw, 44) != 0x105
        || !matches!(read32(raw, 48), 0x300000 | 0x300004)
    {
        return None;
    }
    let mut bytes = 4096u64;
    for (extent, block) in [
        (read64(raw, 16), bw),
        (u64::from(read32(raw, 24)), bh),
        (u64::from(read16(raw, 28)), bd),
    ] {
        if !(1..=2048).contains(&extent) {
            return None;
        }
        bytes = bytes.checked_mul(extent.div_ceil(block))?;
    }
    Some((bytes, 4096))
}

#[test]
fn r32_uint_volume_allocation_pads_five_depth_blocks() {
    let mut raw = [0; 56];
    for (offset, value) in [
        (0, 4u32), (16, 8), (24, 8), (28, 0x10028), (32, 42),
        (36, 1), (44, 0x105), (48, 0x300004),
    ] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for alignment in [0u64, 4096] {
        raw[8..16].copy_from_slice(&alignment.to_le_bytes());
        assert_eq!(phoenix_v11_shape(&raw), Some((20480, 4096)));
        assert_eq!(resource_desc_size(&raw), 20480);
    }
    for (format, bytes) in [(62, 12288), (57, 12288)] {
        raw[32] = format;
        assert_eq!(phoenix_v11_shape(&raw), Some((bytes, 4096)));
        raw[16] = 9;
        assert_eq!(resource_desc_size(&raw), if format == 62 { 12288 } else { 24576 });
        raw[16] = 8;
    }
    raw[32] = 42;
    raw[30] = 2;
    assert_eq!(phoenix_v11_shape(&raw), None);
}

#[test]
fn rg16f_volume_allocation_rounds_height_to_sixteen() {
    let mut raw = [0; 56];
    for (offset, value) in [
        (0, 4u32), (16, 30), (24, 17), (28, 0x10020), (32, 34),
        (36, 1), (44, 0x105), (48, 0x300004),
    ] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(phoenix_v11_shape(&raw), Some((131072, 4096)));
    assert_eq!(resource_desc_size(&raw), 131072);
    raw[24] = 16;
    assert_eq!(phoenix_v11_shape(&raw), Some((65536, 4096)));
    raw[36] = 2;
    assert_eq!(phoenix_v11_shape(&raw), None);
}

#[test]
fn rgba16f_volume_rounds_each_axis_to_a_whole_block() {
    let mut raw = [0; 56];
    for (offset, value) in [
        (0, 4u32), (16, 33), (24, 33), (28, 0x10021), (32, 10),
        (36, 1), (44, 0x105), (48, 0x300004),
    ] {
        raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(phoenix_v11_shape(&raw), Some((512000, 4096)));
    assert_eq!(resource_desc_size(&raw), 512000);
    raw[16] = 8;
    raw[24] = 9;
    raw[28] = 1;
    assert_eq!(phoenix_v11_shape(&raw), Some((8192, 4096)));
    for (offset, value) in [(16, 0), (28, 0), (30, 2), (36, 2), (40, 1), (48, 8)] {
        let mut bad = raw;
        bad[offset] = value;
        assert_eq!(phoenix_v11_shape(&bad), None);
    }
}

fn resource_desc_size(raw: &[u8; 56]) -> u64 {
    if let Some((bytes, _)) = tiled_volume_allocation(raw) {
        return bytes;
    }
    if super::xg_linear_computer::experimental_xg_enabled() {
        if let Some((size, alignment)) =
            super::xg_linear_computer::phoenix_v4_surface_allocation(raw)
        {
            return size.div_ceil(alignment) * alignment;
        }
    }

    let layout = read32(raw, 44);
    if matches!(layout, 0x101 | 0x105 | 0x106 | 0x109 | 0x10a) {
        if let Some((bytes, align)) =
            crate::services::xg_linear_computer::compute_surface_allocation(raw)
        {
            let a = align.max(65536);
            return bytes.div_ceil(a).saturating_mul(a);
        }
    }
    let dim = read32(raw, 0);
    let width = read64(raw, 16);
    let height = u64::from(read32(raw, 24).max(1));
    let depth = u64::from(read16(raw, 28).max(1));
    let mips = u32::from(read16(raw, 30).max(1));
    let fmt = read32(raw, 32);
    if dim == 1 {
        width.div_ceil(65536).saturating_mul(65536)
    } else if let Some(tf) = TextureFormat::from_dxgi(fmt) {
        let mut bytes = 0u64;
        for level in 0..mips {
            let (lw, lh) = TextureFormat::level_extent(
                width.min(u64::from(u32::MAX)) as u32,
                height.min(u64::from(u32::MAX)) as u32,
                level,
            );
            let ld = if dim == 4 { (depth >> level).max(1) } else { 1 };
            bytes = bytes.saturating_add((tf.level_size(lw, lh) as u64).saturating_mul(ld));
        }
        if dim != 4 {
            bytes = bytes.saturating_mul(depth);
        }
        bytes.div_ceil(65536).saturating_mul(65536)
    } else {
        let bpp = dxgi_bytes_per_texel(fmt);
        let mut bytes = 0u64;
        for level in 0..mips {
            let lw = (width >> level).max(1);
            let lh = if dim >= 3 {
                (height >> level).max(1)
            } else {
                1
            };
            let ld = if dim == 4 { (depth >> level).max(1) } else { 1 };
            bytes =
                bytes.saturating_add(lw.saturating_mul(lh).saturating_mul(ld).saturating_mul(bpp));
        }
        if dim != 4 {
            bytes = bytes.saturating_mul(depth);
        }
        bytes.div_ceil(65536).saturating_mul(65536)
    }
}

fn device_get_resource_allocation_info(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // Phoenix CXLVI: support both the existing fixture ABI
    // and the observed hidden-return-buffer-first ABI.
    let (device, out, layout) = {
        let o = objects.lock().unwrap();

        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx, "this-first"),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx, "sret-first"),
            _ => return Err(FAULT),
        }
    };

    let trace = std::env::var_os("XENORA_CXXXII_DESCRIPTOR_TRACE").is_some();

    if out == 0 || !matches!(a.r8, 0 | 1) {
        return Err(FAULT);
    }

    let out_end = out.checked_add(16).ok_or(FAULT)?;

    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)?;

    let object_end = device.checked_add(object_size as u64).ok_or(FAULT)?;

    if out < object_end && device < out_end {
        return Err(FAULT);
    }

    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;

    let num_descs = a.r9 as u32;
    let p_descs = a.get(4, m).map_err(ExitReason::MemoryFault)?;

    if trace {
        eprintln!(
            "[CXLVI] GetResourceAllocationInfo layout={layout} device={device:#x} out={out:#x} node={} count={} descs={p_descs:#x}",
            a.r8, num_descs
        );
    }

    // The documented query takes any descriptor count; the old 64 cap
    // trapped batched allocation queries instead of answering them.
    // 4096 bounds the loop while staying far above init-time batches.
    if num_descs == 0 || num_descs > 4096 || p_descs == 0 {
        return Err(FAULT);
    }

    let desc_end = p_descs
        .checked_add(u64::from(num_descs) * 56)
        .ok_or(FAULT)?;

    if out < desc_end && p_descs < out_end {
        return Err(FAULT);
    }

    let mut total_size = 0u64;
    let mut total_alignment = 65536u64;

    for index in 0..u64::from(num_descs) {
        let mut raw = [0u8; 56];

        let addr = p_descs.checked_add(index * 56).ok_or(FAULT)?;

        m.read_bytes(addr, &mut raw)
            .map_err(ExitReason::MemoryFault)?;

        let dim = read32(&raw, 0);
        let width = read64(&raw, 16);
        let height = read32(&raw, 24);
        let depth = read16(&raw, 28);
        let mips = read16(&raw, 30);
        let format = read32(&raw, 32);

        if trace {
            eprintln!(
                "[CXLVI] allocation-desc index={index} dim={dim} width={width} height={height} depth={depth} mips={mips} format={format} words={:08x?}",
                (0..14).map(|i| read32(&raw, i * 4)).collect::<Vec<_>>()
            );
        }

        // Retain existing supported sizing logic.
        // Exact Xbox texture tiling remains a separate contract.
        if !matches!(dim, 1..=4)
            || width == 0
            || width > (1u64 << 40)
            || mips > 32
            || (dim >= 2 && (height == 0 || depth == 0))
        {
            // A struct-return query has no HRESULT to fail through and
            // a real driver never traps the caller for a bad desc:
            // answer with the same u64::MAX size sentinel the slot-108
            // extended query already uses, instead of faulting init.
            let mut fail = [0u8; 16];
            fail[..8].copy_from_slice(&u64::MAX.to_le_bytes());
            m.write_bytes(out, &fail).map_err(ExitReason::MemoryFault)?;
            return Ok(out);
        }

        if num_descs == 1 && super::xg_linear_computer::experimental_xg_enabled() {
            if let Some((bytes, alignment)) =
                super::xg_linear_computer::phoenix_v4_surface_allocation(&raw)
            {
                let mut info = [0u8; 16];
                info[0..8].copy_from_slice(&bytes.to_le_bytes());
                info[8..16].copy_from_slice(&alignment.to_le_bytes());

                m.write_bytes(out, &info).map_err(ExitReason::MemoryFault)?;

                if trace {
                    eprintln!("[XG-EXPERIMENT] allocation size={bytes} alignment={alignment}");
                }

                return Ok(out);
            }
        }

        let (size, align) = if read32(&raw, 36) > 1 {
            // Same MAX-size sentinel as the validation reject above
            // (and as slot 108), not a guest trap, for a shape this
            // sizing model does not cover.
            let Some(shape) = phoenix_v11_shape(&raw) else {
                let mut fail = [0u8; 16];
                fail[..8].copy_from_slice(&u64::MAX.to_le_bytes());
                m.write_bytes(out, &fail).map_err(ExitReason::MemoryFault)?;
                return Ok(out);
            };
            shape
        } else {
            (resource_desc_size(&raw).max(65536), 65536)
        };
        total_size = total_size.checked_add(align - 1).ok_or(FAULT)? & !(align - 1);
        total_size = total_size.checked_add(size).ok_or(FAULT)?;
        total_alignment = total_alignment.max(align);
    }

    let mut info = [0u8; 16];

    info[0..8].copy_from_slice(&total_size.to_le_bytes());
    info[8..16].copy_from_slice(&total_alignment.to_le_bytes());

    m.write_bytes(out, &info).map_err(ExitReason::MemoryFault)?;

    if trace {
        eprintln!(
            "[CXLVI] allocation-result size={total_size} alignment={total_alignment} result=ok"
        );
    }

    Ok(out)
}

// PHOENIX_V90_MSAA_CONSOLE_LAYOUT: console footprint for 2D single-mip
// multisampled textures in layout word 0, matching the native reference.
// Resource flags pick the console swizzle: depth uses SW_64KB_Z_X and render
// targets SW_64KB_R_X (64 KiB blocks); other 2D targets use SW_4KB_S (4 KiB
// blocks). A thin MSAA block spans `1 << w` by `1 << (elements_log2 - w)`
// elements, where `elements_log2 = block_log2 - element_log2 - samples_log2`
// and `w = (elements_log2 + wide) / 2`. Dimensions pad to whole blocks and
// the footprint rounds to the layout alignment. A stencil plane follows the
// depth plane at the next block boundary. Both console profiles share this
// geometry: their pipe configuration changes XOR addressing only. Formats
// without a power-of-two element size or block-compressed formats return
// None and keep the existing conservative model below.
fn phoenix_msaa_console_shape(raw: &[u8; 56]) -> Option<(u64, u64)> {
    let flags = read32(raw, 48);
    let block_log2: u32 = if flags & 3 != 0 { 16 } else { 12 };
    let block_bytes = 1u64 << block_log2;
    let align = read64(raw, 8);
    let width = read64(raw, 16);
    let height = u64::from(read32(raw, 24));
    let slices = u64::from(read16(raw, 28));
    let fmt = read32(raw, 32);
    let samples = u64::from(read32(raw, 36));

    // Reference console format table: (bytes per element, stencil plane).
    let (bytes, stencil) = match fmt {
        1..=4 => (16u64, false),
        9..=18 => (8, false),
        19..=22 | 44..=47 => (4, true),
        23..=43 | 67 | 87..=93 | 116 | 117 => (4, false),
        48..=59 | 85 | 86 | 115 => (2, false),
        118..=120 => (2, true),
        60..=65 => (1, false),
        _ => return None,
    };
    let samples_log2 = samples.trailing_zeros();
    let plane_bytes = |element_bytes: u64| -> Option<u64> {
        let element_log2 = element_bytes.trailing_zeros();
        let elements_log2 = block_log2.checked_sub(element_log2 + samples_log2)?;
        let wide = samples_log2 & 1 == 0 || block_log2 & 1 != 0;
        let bw_log2 = (elements_log2 + u32::from(wide)) / 2;
        let block_w = 1u64 << bw_log2;
        let block_h = 1u64 << (elements_log2 - bw_log2);
        let pitch = width.checked_next_multiple_of(block_w)?;
        let rows = height.checked_next_multiple_of(block_h)?;
        pitch
            .checked_mul(rows)?
            .checked_mul(element_bytes)?
            .checked_mul(samples)?
            .checked_mul(slices)
    };
    let mut size = plane_bytes(bytes)?;
    if stencil {
        let stencil_size = plane_bytes(1)?;
        size = size
            .checked_next_multiple_of(block_bytes)?
            .checked_add(stencil_size)?;
    }
    let alignment = align.max(block_bytes);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some((size.checked_next_multiple_of(alignment)?, alignment))
}

// PHOENIX_FIRST_LIGHT_V11: the console extended allocation query. The result
// is allocation metadata, NOT an allocation, resource, GPU binding or PSO.
// 72-byte DESC1 records, 24-byte {offset, alignment, size} records.
fn phoenix_v11_shape(raw: &[u8; 56]) -> Option<(u64, u64)> {
    if let Some(shape) = tiled_volume_allocation(raw) {
        return Some(shape);
    }
    let dim = read32(raw, 0);
    let align = read64(raw, 8);
    let w = read64(raw, 16);
    let h = u64::from(read32(raw, 24));
    let d = u64::from(read16(raw, 28));
    let mips = u32::from(read16(raw, 30));
    let fmt = read32(raw, 32);
    let samples = u64::from(read32(raw, 36));
    let quality = read32(raw, 40);
    let layout = read32(raw, 44);
    if !matches!(dim, 1..=4)
        || w == 0
        || w > (1u64 << 40)
        || h == 0
        || d == 0
        || mips > 32
        || !matches!(samples, 1 | 2 | 4 | 8)
        || quality != 0
    {
        return None;
    }
    if dim == 1 {
        if h != 1 || d != 1 || mips != 1 || samples != 1 || fmt != 0 || !matches!(align, 0 | 65536)
        {
            return None;
        }
        return Some((w.checked_add(65535)? & !65535, 65536));
    }
    if w > 16384 || h > 16384 || d > 2048 || (dim == 2 && h != 1) {
        return None;
    }
    if samples > 1 && (dim != 3 || mips != 1 || layout != 0) {
        return None;
    }
    if samples > 1
        && let Some(shape) = phoenix_msaa_console_shape(raw)
    {
        return Some(shape);
    }
    if samples == 1 && super::xg_linear_computer::experimental_xg_enabled() {
        if let Some(shape) = super::xg_linear_computer::linear_attachment_allocation(raw) {
            return Some(shape);
        }
        if let Some((bytes, a)) = super::xg_linear_computer::phoenix_v4_surface_allocation(raw) {
            return Some((bytes, a));
        }
    }
    if samples == 1 && layout == 0x102 && dim == 3 {
        return phoenix_v70_sw256bd_shape(raw);
    }
    if samples == 1 && matches!(layout, 0x101 | 0x105 | 0x106 | 0x109 | 0x10a) {
        return super::xg_linear_computer::compute_surface_allocation(raw);
    }
    // Console layout word 0x100 = mode 0 (linear): same standard
    // conservative sizing as layout 0/1 below (modes 1/5/9 and the
    // 0x102 SW_256B_D tile shape are dispatched above).
    if !matches!(layout, 0 | 1 | 0x100) {
        return None;
    }
    // Format classes are explicit; never guess an unknown format's byte size.
    let (bw, bh, bpb): (u64, u64, u64) = match fmt {
        1..=4 => (1, 1, 16),
        5..=8 => (1, 1, 12),
        9..=22 => (1, 1, 8),
        23..=32 | 39..=47 | 67 | 87..=93 => (1, 1, 4),
        33..=38 => (1, 1, 4), // R16G16: two 16-bit channels
        48..=59 | 85 | 86 | 115 => (1, 1, 2),
        60..=65 => (1, 1, 1),
        70..=72 | 79..=81 => (4, 4, 8),
        73..=78 | 82..=84 | 94..=99 => (4, 4, 16),
        _ => return None,
    };
    if samples > 1 && (bw != 1 || bh != 1) {
        return None;
    }
    let natural = 64 - (w.max(h).max(if dim == 4 { d } else { 1 })).leading_zeros();
    let levels = if mips == 0 { natural } else { mips };
    if levels == 0 || levels > natural {
        return None;
    }
    // Standard conservative allocation model for unknown native swizzles;
    // default MSAA placement alignment is 4 MiB, normal textures 64 KiB.
    let a = if samples > 1 {
        4u64 * 1024 * 1024
    } else {
        65536
    };
    if align != 0 && align != a {
        return None;
    }
    let mut size = 0u64;
    for level in 0..levels {
        let x = (w >> level).max(1).div_ceil(bw);
        let y = (h >> level).max(1).div_ceil(bh);
        let z = if dim == 4 { (d >> level).max(1) } else { d };
        size = size.checked_add(
            x.checked_mul(y)?
                .checked_mul(z)?
                .checked_mul(bpb)?
                .checked_mul(samples)?,
        )?;
    }
    Some((size.checked_add(a - 1)? & !(a - 1), a))
}
// PHOENIX_V70_SW256BD: layout word 0x102 is 0x100 | swizzle mode 2 in the
// console layout-word rule (public XCL/Leonida models of the console layout
// library agree: 0x100 | AddrLib mode; mode 2 = SW_256B_D). Sizing uses the
// same documented 256-byte tile geometry as the in-repo AddrLib-differential
// tiling model (xenora-texture TiledSurfaceLayout): elements per tile from
// the byte-per-element size, split ceil/floor across x/y, edge tiles padded.
// Bounded to the observed guest shape class: 2D, single sample,
// uncompressed formats, mip chains sized per level for levels larger than
// one tile (sub-tile tail packing is not modeled); alignment follows the
// existing conservative 64 KiB model. Allocation metadata only: no
// 256B_D detile/element-offset claim.
fn phoenix_v70_sw256bd_shape(raw: &[u8; 56]) -> Option<(u64, u64)> {
    let align = read64(raw, 8);
    let w = read64(raw, 16);
    let h = u64::from(read32(raw, 24));
    let d = u64::from(read16(raw, 28));
    let mips = u32::from(read16(raw, 30));
    let fmt = read32(raw, 32);
    let samples = u64::from(read32(raw, 36));
    let quality = read32(raw, 40);
    if read32(raw, 0) != 3
        || samples != 1
        || quality != 0
        || mips > 32
        || d == 0
        || w == 0
        || w > 16384
        || h == 0
        || h > 16384
    {
        return None;
    }
    if align != 0 && align != 65536 {
        return None;
    }
    let bpb: u64 = match fmt {
        1..=4 => 16,
        5..=8 => 12,
        9..=22 => 8,
        23..=32 | 39..=47 | 67 | 87..=93 => 4,
        33..=38 => 4,
        48..=59 | 85 | 86 | 115 => 2,
        60..=65 => 1,
        _ => return None,
    };
    if !bpb.is_power_of_two() {
        return None;
    }
    let elem_bits = 8 - bpb.trailing_zeros();
    let x_bits = elem_bits.div_ceil(2);
    let y_bits = elem_bits / 2;
    // PHOENIX_V70_SW256BD_MIPS: mip chains size per level with the same
    // tile geometry (rerun #24: fmt26 R11G11B10_FLOAT 1280x720, 5 mips,
    // rejected while mips==1 was required). Every level here is far larger
    // than one tile, so no sub-tile tail packing arises; levels shrink to
    // a single tile minimum through the same ceil formula.
    let natural = 64 - w.max(h).leading_zeros();
    let levels = if mips == 0 { natural } else { mips };
    if levels == 0 || levels > natural {
        return None;
    }
    let mut size = 0u64;
    for level in 0..levels {
        let lw = (w >> level).max(1);
        let lh = (h >> level).max(1);
        let tiles_x = lw.div_ceil(1u64 << x_bits);
        let tiles_y = lh.div_ceil(1u64 << y_bits);
        size = size.checked_add(tiles_x.checked_mul(tiles_y)?.checked_mul(256)?)?;
    }
    let size = size.checked_mul(d)?;
    Some((size.checked_add(65535)? & !65535, 65536))
}

// PHOENIX-V36.7: only the observed ordinary single-sample A8 RT
// extension shape. The final word's meaning is not established. This
// admits allocation metadata, not a resource or a native texture.
fn phoenix_v367_a8_allocation(desc: &[u8; 72], enabled: bool) -> Option<(u64, u64)> {
    let raw: &[u8; 56] = desc[..56].try_into().ok()?;
    if !enabled
        || read32(raw, 0) != 3
        || !matches!(read32(raw, 32), 65 | 87)
        || read32(raw, 36) != 1
        || read32(raw, 40) != 0
        || read32(raw, 44) != 0
        || read32(raw, 48) != 0x00300001
        || read16(raw, 28) != 1
        || read16(raw, 30) != 1
        || read64(raw, 8) != 0
        || desc[56..64].iter().any(|&b| b != 0)
        || read32(desc, 64) != 1
    {
        return None;
    }
    phoenix_v11_shape(raw)
}

#[cfg(test)]
#[test]
fn phoenix_v70_dxgi_format_mapping_distinct() {
    use crate::graphics::TextureFormat;
    assert!(matches!(
        TextureFormat::from_dxgi(10),
        Some(TextureFormat::Rgba16Float)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(26),
        Some(TextureFormat::R11G11B10Float)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(28),
        Some(TextureFormat::Rgba8Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(42),
        Some(TextureFormat::R32Uint)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(61),
        Some(TextureFormat::R8Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(62),
        Some(TextureFormat::R8Uint)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(21),
        Some(TextureFormat::R32FloatX8X24Typeless)
    ));
    assert_eq!(
        TextureFormat::R32FloatX8X24Typeless.level_size(2560, 1440),
        2560 * 1440 * 8
    );
    assert_eq!(TextureFormat::R8Uint.level_size(640, 360), 640 * 360);
    assert!(matches!(
        TextureFormat::from_dxgi(71),
        Some(TextureFormat::Bc1Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(77),
        Some(TextureFormat::Bc3Unorm)
    ));
    assert!(matches!(
        TextureFormat::from_dxgi(98),
        Some(TextureFormat::Bc7Unorm)
    ));
    // BC3/BC7: ceil(w/4)*ceil(h/4)*16 packed bytes per level.
    assert_eq!(TextureFormat::Bc3Unorm.level_size(8, 4), 2 * 1 * 16);
    assert_eq!(TextureFormat::Bc7Unorm.level_size(5, 5), 2 * 2 * 16);
    assert!(
        matches!(
            TextureFormat::from_dxgi(24),
            Some(TextureFormat::Rgb10A2Unorm)
        ),
        "R10G10B10A2_UNORM must map to its own variant, not alias R16G16B16A16_FLOAT"
    );
    assert!(
        TextureFormat::from_dxgi(67).is_none(),
        "R9G9B9E5_SHAREDEXP must not alias R11G11B10_FLOAT"
    );
    assert_eq!(
        TextureFormat::R11G11B10Float.level_size(1280, 720),
        1280 * 720 * 4
    );
    assert_eq!(
        TextureFormat::Rgba16Float.level_size(1280, 720),
        1280 * 720 * 8
    );
    // Allocation table: DXGI 33 (R16G16_TYPELESS) is 8 bytes per texel.
    let mut d = [0u8; 56];
    for (o, v) in [(0, 3u32), (16, 32), (24, 32), (32, 33), (36, 1)] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(phoenix_v11_shape(&d), Some((65536, 65536)));
}

#[cfg(test)]
#[test]
fn phoenix_v70_sw256bd_allocation_bounded() {
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 1280),
        (24, 720),
        (32, 42),
        (36, 1),
        (44, 0x102),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    // R32_UINT 1280x720: 8x8-element tiles, 160x90 tiles of 256 B, padded to 64 KiB.
    let expect = (160u64 * 90 * 256).div_ceil(65536) * 65536;
    assert_eq!(phoenix_v11_shape(&d), Some((expect, 65536)));
    for format in 33u32..=38 {
        let mut rg16 = d;
        rg16[32..36].copy_from_slice(&format.to_le_bytes());
        assert_eq!(phoenix_v11_shape(&rg16), Some((expect, 65536)));
    }
    for (offset, value) in [(36, 2u32), (30, 99), (44, 0x103), (32, 73), (0, 2)] {
        let mut bad = d;
        if offset == 30 {
            bad[offset..offset + 2].copy_from_slice(&u16::to_le_bytes(value as u16));
        } else {
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            phoenix_v11_shape(&bad),
            None,
            "offset {offset} value {value}"
        );
    }
    // Odd extents pad to whole tiles: 1281x721 -> 161x91 tiles.
    let mut odd = d;
    odd[16..20].copy_from_slice(&1281u32.to_le_bytes());
    odd[24..28].copy_from_slice(&721u32.to_le_bytes());
    let expect_odd = (161u64 * 91 * 256).div_ceil(65536) * 65536;
    assert_eq!(phoenix_v11_shape(&odd), Some((expect_odd, 65536)));
    // Mip chain (rerun #24 shape): fmt26 1280x720, 5 mips, per-level tiles.
    {
        let mut chain = d;
        chain[32..36].copy_from_slice(&26u32.to_le_bytes());
        chain[30..32].copy_from_slice(&5u16.to_le_bytes());
        let per_level = [160u64 * 90, 80 * 45, 40 * 23, 20 * 12, 10 * 6];
        let expect = (per_level.iter().sum::<u64>() * 256).div_ceil(65536) * 65536;
        assert_eq!(phoenix_v11_shape(&chain), Some((expect, 65536)));
    }
    // Cross-check against the differential-tested xenora-texture tile model
    // (SW_256B_S shares the 256-byte tile geometry): the loader sizing must
    // equal the crate's tiled byte length padded to the 64 KiB model.
    use xenora_texture::{ElementLayout, SwizzleMode, TiledSurfaceDesc, TiledSurfaceLayout};
    for (w, h, fmt, bpp) in [
        (1280u64, 720u64, 42u32, 4u32),
        (1279, 719, 42, 4),
        (256, 256, 61, 1),
        (255, 129, 56, 2),
        (640, 480, 10, 8),
        (333, 77, 1, 16),
        (1, 1, 42, 4),
        (17, 9, 48, 2),
    ] {
        let mut x = d;
        x[16..20].copy_from_slice(&(w as u32).to_le_bytes());
        x[24..28].copy_from_slice(&(h as u32).to_le_bytes());
        x[32..36].copy_from_slice(&fmt.to_le_bytes());
        let layout = TiledSurfaceLayout::new(TiledSurfaceDesc {
            width: w as usize,
            height: h as usize,
            element: ElementLayout::from_bytes(bpp as usize).unwrap(),
            swizzle: SwizzleMode::Micro256BS,
            pipe_bank_xor: 0,
        })
        .unwrap();
        let expect = (layout.tiled_byte_len() as u64).div_ceil(65536) * 65536;
        assert_eq!(
            phoenix_v11_shape(&x),
            Some((expect, 65536)),
            "w={w} h={h} fmt={fmt}"
        );
    }
}

#[cfg(test)]
#[test]
fn phoenix_v36_7_observed_a8_allocation() {
    let mut d = [0u8; 72];
    for (o, v) in [
        (0, 3u32),
        (16, 3840),
        (24, 2160),
        (28, 0x10001),
        (32, 65),
        (36, 1),
        (48, 0x00300001),
        (64, 1),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(phoenix_v367_a8_allocation(&d, true), Some((8323072, 65536)));
    assert_eq!(phoenix_v367_a8_allocation(&d, false), None);
    // The shared sizing path must calculate the same result independently.
    let raw: &[u8; 56] = d[..56].try_into().unwrap();
    assert_eq!(phoenix_v11_shape(raw), Some((8323072, 65536)));
    for (offset, value) in [
        (32, 189u32),
        (32, 190),
        (36, 4),
        (48, 1),
        (56, 1),
        (60, 1),
        (64, 2),
        (24, 0),
    ] {
        let mut bad = d;
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(phoenix_v367_a8_allocation(&bad, true), None);
    }
    // Use the dimensions, not a constant derived from the log.
    d[16..20].copy_from_slice(&256u32.to_le_bytes());
    d[24..28].copy_from_slice(&128u32.to_le_bytes());
    assert_eq!(phoenix_v367_a8_allocation(&d, true), Some((65536, 65536)));
}

#[test]
fn phoenix_msaa_console_shape_matches_reference_and_preflight() {
    use crate::memory::MemoryPermissions;

    fn desc(fmt: u32, flags: u32) -> [u8; 56] {
        let mut d = [0u8; 56];
        for (o, v) in [(0, 3u32), (16, 1), (24, 1)] {
            d[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&fmt.to_le_bytes());
        d[36..40].copy_from_slice(&4u32.to_le_bytes());
        d[48..52].copy_from_slice(&flags.to_le_bytes());
        d
    }

    // Both console profiles (Series S and Series X) use the same console
    // block geometry and alignment; the pipe configuration selects XOR
    // addressing only. The observed 1x1 4x MSAA RGBA8 render target uses
    // SW_64KB_R_X: one 64x64-element MSAA block (64 KiB), 64 KiB aligned.
    let rt = desc(28, 1);
    assert_eq!(phoenix_v11_shape(&rt), Some((65536, 65536)));
    // The observed 1x1 4x MSAA depth+stencil target uses SW_64KB_Z_X: a
    // 64 KiB depth plane plus a 32 KiB stencil plane from offset 64 KiB,
    // rounded up to the 64 KiB alignment.
    let ds = desc(19, 2);
    assert_eq!(phoenix_v11_shape(&ds), Some((131072, 65536)));

    // The guest-chosen base is 64 KiB aligned but not 4 MiB aligned; it must
    // be accepted at the console alignment and refused at a real misalignment.
    let mut m = GuestMemory::new();
    m.map_region(0x1830000000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let mut clear = [0u8; 20];
    clear[..4].copy_from_slice(&28u32.to_le_bytes());
    m.write_bytes(0x1830000100, &clear).unwrap();
    let mut raw = [0u8; 64];
    raw[..56].copy_from_slice(&rt);
    assert_eq!(
        phoenix_v13_msaa_placed_preflight(&raw, 0x1830000100, 0x1857200000, 6, &m),
        Ok((65536, 65536, 28, 28, false))
    );
    assert_eq!(
        phoenix_v13_msaa_placed_preflight(&raw, 0x1830000100, 0x1857200008, 6, &m),
        Err("MSAA placement alignment")
    );

    clear[..4].copy_from_slice(&20u32.to_le_bytes());
    clear[4..8].copy_from_slice(&1.0f32.to_bits().to_le_bytes());
    m.write_bytes(0x1830000100, &clear).unwrap();
    raw[..56].copy_from_slice(&ds);
    assert_eq!(
        phoenix_v13_msaa_placed_preflight(&raw, 0x1830000100, 0x1857200000, 6, &m),
        Ok((131072, 65536, 19, 20, false))
    );
    assert_eq!(
        phoenix_v13_msaa_placed_preflight(&raw, 0x1830000100, 0x1857208000, 6, &m),
        Err("MSAA placement alignment")
    );
}

#[test]
fn phoenix_v11_layout_0x100_linear_a8_shape() {
    // Observed sustained-run reject: fmt65 2048x2048, layout word 0x100,
    // flags word 0x300000. Mode 0 (linear) sizes like the standard model:
    // 2048*2048*1bpp padded to the 64 KiB allocation alignment.
    let mut d = [0u8; 56];
    for (o, v) in [
        (0, 3u32),
        (16, 2048),
        (24, 2048),
        (32, 65),
        (36, 1),
        (44, 0x100),
        (48, 0x300000),
    ] {
        d[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[28..30].copy_from_slice(&1u16.to_le_bytes());
    d[30..32].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(phoenix_v11_shape(&d), Some((4194304, 65536)));
}

fn phoenix_v11_allocation_info2(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let (device, out) = {
        let o = objects.lock().map_err(|_| FAULT)?;
        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx),
            _ => return Err(FAULT),
        }
    };
    // Same raised descriptor-count bound as the slot-25 query above.
    if out == 0 || !matches!(a.r8, 0 | 1) || !(1..=4096).contains(&a.r9) {
        return Err(FAULT);
    }
    let descs = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let infos = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let count = a.r9;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!(
            "[PHOENIX-V52-ALLOC2-ENTRY] out={out:#x} device={device:#x} visible={:#x} count={count} descs={descs:#x} infos={infos:#x}",
            a.r8
        );
    }
    if descs == 0 {
        return Err(FAULT);
    }
    let disjoint = |p: u64, n: u64, q: u64, k: u64| match (p.checked_add(n), q.checked_add(k)) {
        (Some(x), Some(y)) => x <= q || y <= p,
        _ => false,
    };
    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)? as u64;
    if !disjoint(out, 16, descs, count * 72)
        || !disjoint(out, 16, device, object_size)
        || (infos != 0
            && (!disjoint(infos, count * 24, descs, count * 72)
                || !disjoint(infos, count * 24, out, 16)
                || !disjoint(infos, count * 24, device, object_size)))
    {
        return Err(FAULT);
    }
    m.check_write(out, 16).map_err(ExitReason::MemoryFault)?;
    if infos != 0 {
        m.check_write(infos, (count * 24) as usize)
            .map_err(ExitReason::MemoryFault)?;
    }
    // Snapshot and validate every input before publishing either output.
    let mut total = 0u64;
    let mut alignment = 0u64;
    let mut records = Vec::new();
    for i in 0..count {
        let mut desc = [0u8; 72];
        m.read_bytes(descs.checked_add(i * 72).ok_or(FAULT)?, &mut desc)
            .map_err(ExitReason::MemoryFault)?;
        let raw: &[u8; 56] = desc[..56].try_into().map_err(|_| FAULT)?;
        // DESC1's sampler-feedback mip region is not covered yet.
        // PHOENIX_FIRST_LIGHT_V12: ordinary multisample resources cannot be
        // feedback maps. An opaque final extension word is not allocation data
        // in this bounded case. Keep rejecting unsupported feedback regions.
        let ordinary_msaa = read32(raw, 0) == 3
            && matches!(read32(raw, 36), 2 | 4 | 8)
            && !matches!(read32(raw, 32), 189 | 190)
            && desc[56..64].iter().all(|b| *b == 0);
        let shape = if desc[56..68].iter().all(|b| *b == 0) || ordinary_msaa {
            if ordinary_msaa && desc[64..68].iter().any(|b| *b != 0) {
                eprintln!(
                    "[PHOENIX-V12-ALLOC2] ordinary MSAA opaque extension={:02x?}",
                    &desc[64..68]
                );
            }
            phoenix_v11_shape(raw)
        } else {
            // PHOENIX_V70_ALLOC2_EXT: a nonzero DESC1 extension word does not
            // by itself change the standard allocation size. Try the narrow
            // observed A8 pattern first, then the standard shape model for
            // ordinary formats. Sampler-feedback formats (189/190) stay
            // rejected: their mip-region sizing is not modeled here.
            // Word 56 set remains a rejection (existing contract); words at
            // 60/64 in the observed guest desc (0x01000000 / 1) do not by
            // themselves change standard allocation sizing.
            let word60_only = desc[56..60].iter().all(|b| *b == 0);
            let admitted = phoenix_v367_a8_allocation(
                &desc,
                std::env::var_os("XENORA_PHOENIX_V36_7_ALLOC2").is_some_and(|v| v == "1"),
            )
            .or_else(|| {
                if !word60_only || matches!(read32(raw, 32), 189 | 190) {
                    None
                } else {
                    phoenix_v11_shape(raw)
                }
            });
            if let Some((size, align)) = admitted {
                eprintln!(
                    "[PHOENIX-V37.0-ALLOC2-RT] index={i} size={size} alignment={align} opaque extension=1; allocation metadata only"
                );
            }
            admitted
        };
        let Some((size, align)) = shape else {
            let mut fail = [0u8; 16];
            fail[..8].copy_from_slice(&u64::MAX.to_le_bytes());
            m.write_bytes(out, &fail).map_err(ExitReason::MemoryFault)?;
            eprintln!(
                "[PHOENIX-V11-ALLOC2] rejected index={i} dim={} fmt={} samples={} layout={} flags={:#x} size={}x{} mips={} depth={} align={} tail={:02x?}",
                read32(raw, 0),
                read32(raw, 32),
                read32(raw, 36),
                read32(raw, 44),
                read32(raw, 48),
                read32(raw, 16),
                read32(raw, 24),
                read16(raw, 30),
                read16(raw, 28),
                read64(raw, 8),
                &desc[56..68]
            );
            return Ok(out);
        };
        if align == 0 || !align.is_power_of_two() {
            return Err(FAULT);
        }
        let offset = total.checked_add(align - 1).ok_or(FAULT)? & !(align - 1);
        total = offset.checked_add(size).ok_or(FAULT)?;
        alignment = alignment.max(align);
        records.extend_from_slice(&offset.to_le_bytes());
        records.extend_from_slice(&align.to_le_bytes());
        records.extend_from_slice(&size.to_le_bytes());
        eprintln!(
            "[PHOENIX-V11-ALLOC2] index={i} dim={} fmt={} samples={} offset={offset:#x} size={size:#x} alignment={align:#x}",
            read32(raw, 0),
            read32(raw, 32),
            read32(raw, 36)
        );
    }
    let mut aggregate = [0u8; 16];
    aggregate[..8].copy_from_slice(&total.to_le_bytes());
    aggregate[8..].copy_from_slice(&alignment.to_le_bytes());
    if infos != 0 {
        m.write_bytes(infos, &records)
            .map_err(ExitReason::MemoryFault)?;
    }
    m.write_bytes(out, &aggregate)
        .map_err(ExitReason::MemoryFault)?;
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        eprintln!("[PHOENIX-V52-ALLOC2-EXIT] total={total:#x} alignment={alignment:#x}");
    }
    Ok(out)
}

fn device_get_custom_heap_properties(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    // CXVII: support the existing this-first fixture ABI and the observed
    // hidden-return-buffer-first ABI. Never select an unregistered device.
    let (device, out, layout) = {
        let o = objects.lock().unwrap();
        match (o.0.get(&a.rcx), o.0.get(&a.rdx)) {
            (Some(x), None) if x.kind == Kind::Device => (a.rcx, a.rdx, "this-first"),
            (None, Some(x)) if x.kind == Kind::Device => (a.rdx, a.rcx, "sret-first"),
            _ => return Err(FAULT),
        }
    };
    // Only one node is advertised by this compatibility device.
    if out == 0 || !matches!(a.r8, 0 | 1) {
        return Err(FAULT);
    }
    let end = out.checked_add(20).ok_or(FAULT)?;
    let object_size = m.heap_allocation_size(PROCESS_HEAP, device).ok_or(FAULT)?;
    let object_end = device.checked_add(object_size as u64).ok_or(FAULT)?;
    if out < object_end && device < end {
        return Err(FAULT);
    }
    // The existing ARCHITECTURE feature reports cache-coherent UMA.
    // All supported custom heap descriptions use L0; type is CUSTOM (4).
    let cpu_page: u32 = match a.r9 {
        1 => 1,     // DEFAULT: NOT_AVAILABLE
        2 | 3 => 3, // UPLOAD/READBACK: WRITE_BACK
        _ => return Err(FAULT),
    };
    let words = [4u32, cpu_page, 1, 1, 1];
    let mut props = [0u8; 20];
    for (i, word) in words.iter().enumerate() {
        props[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    m.check_write(out, props.len())
        .map_err(ExitReason::MemoryFault)?;
    m.write_bytes(out, &props)
        .map_err(ExitReason::MemoryFault)?;
    if std::env::var_os("XENORA_CXVII_HEAP_TRACE").is_some() {
        eprintln!(
            "[phoenix-cxvii] GetCustomHeapProperties layout={layout} device={device:#x} out={out:#x} node={} heap={} props={words:?}",
            a.r8, a.r9
        );
    }
    Ok(out)
}

fn device_get_copyable_footprints(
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
    if a.rdx == 0 {
        return Ok(0);
    }
    let mut desc = [0u8; 56];
    m.read_bytes(a.rdx, &mut desc)
        .map_err(ExitReason::MemoryFault)?;
    let dim = read32(&desc, 0);
    let base_w = read64(&desc, 16).max(1);
    let base_h = read32(&desc, 24).max(1);
    let base_depth = read16(&desc, 28).max(1);
    let fmt = read32(&desc, 32);
    let first = a.r8 as u32;
    let count = (a.r9 as u32).min(32);
    let base_offset = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let p_layouts = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let p_num_rows = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let p_row_size = a.get(7, m).map_err(ExitReason::MemoryFault)?;
    let p_total = a.get(8, m).map_err(ExitReason::MemoryFault)?;

    let mut cur_offset = base_offset;
    let mut total_bytes = 0u64;
    for idx in 0..count {
        let sub = first + idx;
        let (w, h, d, rows, row_bytes, pitch) = if dim == 1 {
            let row_bytes = base_w;
            let pitch = ((row_bytes + 255) / 256 * 256).min(u64::from(u32::MAX)) as u32;
            (
                base_w.min(u64::from(u32::MAX)) as u32,
                1u32,
                1u32,
                1u32,
                row_bytes,
                pitch,
            )
        } else {
            let shift = sub.min(30);
            let w = ((base_w >> shift).max(1)).min(u64::from(u32::MAX)) as u32;
            let h = (base_h >> shift).max(1);
            let d = u32::from(base_depth);
            let (rows, row_bytes) = if fmt == 71 {
                // BC1: 4x4 blocks, 8 bytes/block
                (h.div_ceil(4), u64::from(w.div_ceil(4)) * 8)
            } else {
                (h, u64::from(w) * 4)
            };
            let pitch = ((row_bytes + 255) / 256 * 256).min(u64::from(u32::MAX)) as u32;
            (w, h, d, rows, row_bytes, pitch)
        };
        let aligned_offset = cur_offset.div_ceil(512) * 512;
        if p_layouts != 0 {
            let mut layout = [0u8; 32];
            layout[0..8].copy_from_slice(&aligned_offset.to_le_bytes());
            layout[8..12].copy_from_slice(&fmt.to_le_bytes());
            layout[12..16].copy_from_slice(&w.to_le_bytes());
            layout[16..20].copy_from_slice(&h.to_le_bytes());
            layout[20..24].copy_from_slice(&d.to_le_bytes());
            layout[24..28].copy_from_slice(&pitch.to_le_bytes());
            m.write_bytes(p_layouts + u64::from(idx) * 32, &layout)
                .map_err(ExitReason::MemoryFault)?;
        }
        if p_num_rows != 0 {
            m.write_u32(p_num_rows + u64::from(idx) * 4, rows)
                .map_err(ExitReason::MemoryFault)?;
        }
        if p_row_size != 0 {
            m.write_u64(p_row_size + u64::from(idx) * 8, row_bytes)
                .map_err(ExitReason::MemoryFault)?;
        }
        let sub_bytes = u64::from(pitch) * u64::from(rows.saturating_sub(1)) * u64::from(d)
            + u64::from(pitch) * u64::from(d.saturating_sub(1))
            + row_bytes;
        total_bytes = aligned_offset
            .saturating_sub(base_offset)
            .saturating_add(sub_bytes);
        cur_offset = aligned_offset.saturating_add(sub_bytes);
    }
    if p_total != 0 {
        m.write_u64(p_total, total_bytes)
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}
