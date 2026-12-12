// Optional diagnostics for bounded 72-byte PresentX records.
fn phoenix_v36_9_log_planes(m: &GuestMemory, planes: u64, desc: u64) {
    if !std::env::var_os("XENORA_PHOENIX_V36_9_PLANE_LOG").is_some_and(|v| v == "1") {
        return;
    }
    if planes == 0 || planes > crate::graphics::MAX_PRESENT_PLANES as u64 || desc == 0 {
        return;
    }
    let Some(bytes64) = planes.checked_mul(72) else {
        return;
    };
    let Ok(bytes) = usize::try_from(bytes64) else {
        return;
    };
    let Ok(count) = usize::try_from(planes) else {
        return;
    };
    if bytes == 0 || !m.can_read(desc, bytes) {
        return;
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut colour_spaces: Vec<u32> = Vec::new();
    let mut all_words: Vec<[u64; 9]> = Vec::new();
    for i in 0..count {
        let Some(off) = (i as u64).checked_mul(72) else {
            return;
        };
        let Some(base) = desc.checked_add(off) else {
            return;
        };
        let mut words = [0u64; 9];
        for (j, w) in words.iter_mut().enumerate() {
            let Some(addr) = base.checked_add((j as u64) * 8) else {
                return;
            };
            match m.read_u64(addr) {
                Ok(v) => *w = v,
                Err(_) => return,
            }
        }
        let Some(cs_addr) = base.checked_add(0x28) else {
            return;
        };
        let cs = match m.read_u32(cs_addr) {
            Ok(v) => v,
            Err(_) => return,
        };
        colour_spaces.push(cs);
        all_words.push(words);
    }
    let plane0 = all_words.first().copied().unwrap_or([0u64; 9]);
    let key = format!("planes={planes}|cs={colour_spaces:?}|p0={plane0:?}");
    {
        let mut seen = match SEEN.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if seen.contains(&key) || seen.len() >= 64 {
            return;
        }
        seen.push(key);
    }
    let detail: Vec<String> = all_words
        .iter()
        .enumerate()
        .map(|(i, words)| {
            let hex: Vec<String> = words.iter().map(|w| format!("{w:#x}")).collect();
            format!(
                "p{i}:cs={} w0={:#x} w1={:#x} words=[{}]",
                colour_spaces[i],
                words[0],
                words[1],
                hex.join(",")
            )
        })
        .collect();
    eprintln!(
        "[PresentX] planes={planes} desc={desc:#x} {}",
        detail.join(" ")
    );
}

// Options and frame tokens are opaque. Never dereference the options pointer.
fn phoenix_v36_5_present_prefix(
    memory: &GuestMemory,
    planes: u64,
    desc: u64,
    _options: u64,
) -> Vec<crate::graphics::GuestPresentPlane> {
    phoenix_v36_9_log_planes(memory, planes, desc);
    crate::graphics::parse_guest_present_planes(memory, planes, desc).unwrap_or_default()
}

fn present_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) {
    let records =
        phoenix_v36_5_present_prefix(memory, u64::from(args.rdx as u32), args.r8, args.r9);
    let Ok(objects) = objects.lock() else {
        eprintln!("[PresentX] unavailable object table");
        return;
    };
    let Some(queue) = objects.0.get(&args.rcx).filter(|o| o.kind == Kind::Queue) else {
        return;
    };
    let handle = queue.handle;
    let planes: Vec<_> = records
        .iter()
        .filter_map(|record| {
            let obj = objects.0.get(&record.first_resource)?;
            let info = obj.resource.as_ref()?;
            // Keep admission in sync with the RGBA8 snapshot decoder.
            (obj.kind == Kind::Resource
                && obj.parent == queue.parent
                && obj.clxvi_backing.is_some()
                && info.flags == 0x00300005
                && info.format == 28)
                .then_some(crate::graphics::PresentPlane {
                    resource: obj.handle,
                    colour_space: record.colour_space,
                    count: record.count,
                    resources_null: record.resources_null,
                })
        })
        .collect();
    // Hold objects through the cell writes, then release both locks before waking waiters.
    let cells = fence_cell_snapshot(&objects);
    let Ok(mut graphics) = state.graphics.lock() else {
        eprintln!("[PresentX] unavailable graphics context");
        return;
    };
    let changed = graphics.pump_present_fences(memory, &cells);
    drop(objects);
    if !planes.is_empty()
        && let Err(error) = graphics.present_display_planes(handle, &planes)
    {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("[PresentX] skipped frame: {error:?}"));
    }
    drop(graphics);
    for cell in changed {
        state.wake_address(cell, true);
    }
}

#[cfg(test)]
#[test]
fn phoenix_v36_5_present_prefix_validation() {
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_u32(0x10008, 2).unwrap();
    m.write_u64(0x10010, 0x10100).unwrap();
    m.write_u64(0x10100, 0x20000).unwrap();
    // Zero token, an unreadable options pointer, and an empty second plane.
    let parsed = phoenix_v36_5_present_prefix(&m, 2, 0x10000, u64::MAX);
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        (parsed[0].token, parsed[0].count, parsed[0].first_resource),
        (0, 2, 0x20000)
    );
    m.write_u32(0x10050, 1).unwrap();
    m.write_u64(0x10058, 0x10108).unwrap();
    m.write_u64(0x10108, 0x21000).unwrap();
    assert_eq!(phoenix_v36_5_present_prefix(&m, 2, 0x10000, 1).len(), 2);
    for ptr in [0, 1, 0x30000, u64::MAX] {
        m.write_u64(0x10010, ptr).unwrap();
        let parsed = phoenix_v36_5_present_prefix(&m, 2, 0x10000, 0);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].first_resource, 0x21000);
    }
    assert!(phoenix_v36_5_present_prefix(&m, 1, u64::MAX, 0).is_empty());
}
