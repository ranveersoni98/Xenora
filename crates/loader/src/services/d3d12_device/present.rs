// V36.9 Phase 1 (observability only): when XENORA_PHOENIX_V36_9_PLANE_LOG=1,
// log the 72-byte plane records at desc (colour_space dword at +0x28,
// first nine u64 words each), once per distinct (planes, colour_spaces,
// plane0 words) up to 64 lines. Never admits planes>1; the V36.5 prefix
// below still rejects planes!=1 exactly as before, and with the env unset
// this returns before touching guest memory.
fn phoenix_v36_9_log_planes(m: &GuestMemory, planes: u64, desc: u64) {
    if !std::env::var_os("XENORA_PHOENIX_V36_9_PLANE_LOG").is_some_and(|v| v == "1") {
        return;
    }
    if planes == 0 || desc == 0 {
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
    if planes > 1 {
        eprintln!(
            "[PHOENIX-V36.9-PLANES] planes={planes} desc={desc:#x} colour_spaces={colour_spaces:?} {} multiplane-observed (still rejected by V36.5 prefix)",
            detail.join(" ")
        );
    } else {
        eprintln!(
            "[PHOENIX-V36.9-PLANES] planes={planes} desc={desc:#x} colour_spaces={colour_spaces:?} {}",
            detail.join(" ")
        );
    }
}

// V36.5: XCL and ReVIctory agree on the one-plane prefix and
// accept an opaque present-parameters pointer. No verified option layout
// exists here. The opt-in only admits a readable, aligned pointer and
// presents the entire actual surface; no crop/HDR/flip flag semantics claimed.
fn phoenix_v36_5_present_prefix(
    m: &GuestMemory,
    planes: u64,
    desc: u64,
    options: u64,
    enabled: bool,
) -> Result<(u64, u64), ExitReason> {
    if planes != 1 || desc == 0 || desc % 8 != 0 || !m.can_read(desc, 24) {
        eprintln!(
            "[PHOENIX-V36.5-PRESENT-REJECT] invalid plane count/address count={planes} desc={desc:#x}"
        );
        return Err(FAULT);
    }
    if options != 0 {
        if !enabled || options % 4 != 0 || !m.can_read(options, 4) {
            eprintln!(
                "[PHOENIX-V36.5-PRESENT-REJECT] invalid or disabled parameter block {options:#x}"
            );
            return Err(FAULT);
        }
        // Read at most eight independently validated words for diagnostics;
        // do not assume the unknown struct has a fixed size or follow pointers.
        let words: Vec<_> = (0..8u64)
            .map(|i| options.checked_add(i * 4).and_then(|p| m.read_u32(p).ok()))
            .collect();
        eprintln!(
            "[PHOENIX-V36.5-PRESENT-OPTIONS] address={options:#x} words={words:08x?}; experimental opaque options, full-surface output"
        );
    }
    let mut raw = [0u8; 24];
    m.read_bytes(desc, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let token = read64(&raw, 0);
    let count = read32(&raw, 8);
    let resources = read64(&raw, 16);
    eprintln!("[PHOENIX-V36.5-PLANE] token={token:#x} resources={count} array={resources:#x}");
    if token == 0 || count != 1 || resources == 0 || resources % 8 != 0 || !m.can_read(resources, 8)
    {
        eprintln!("[PHOENIX-V36.5-PRESENT-REJECT] unsupported plane prefix");
        return Err(FAULT);
    }
    let ptr = m.read_u64(resources).map_err(ExitReason::MemoryFault)?;
    if ptr == 0 || ptr % 8 != 0 {
        return Err(FAULT);
    }
    Ok((token, ptr))
}
#[cfg(test)]
#[test]
fn phoenix_v36_5_present_prefix_validation() {
    let mut m = GuestMemory::new();
    m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
        .unwrap();
    m.write_u64(0x10000, 7).unwrap();
    m.write_u32(0x10008, 1).unwrap();
    m.write_u64(0x10010, 0x10100).unwrap();
    m.write_u64(0x10100, 0x20000).unwrap();
    m.write_u32(0x10200, 3).unwrap();
    assert_eq!(
        phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, false).unwrap(),
        (7, 0x20000)
    );
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10200, false).is_err());
    assert_eq!(
        phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10200, true).unwrap(),
        (7, 0x20000)
    );
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x10201, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0x30000, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 2, 0x10000, 0, true).is_err());
    assert!(phoenix_v36_5_present_prefix(&m, 1, u64::MAX, 0, true).is_err());
    m.write_u32(0x10008, 2).unwrap();
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, true).is_err());
    m.write_u32(0x10008, 1).unwrap();
    m.write_u64(0x10100, 0).unwrap();
    assert!(phoenix_v36_5_present_prefix(&m, 1, 0x10000, 0, true).is_err());
}

