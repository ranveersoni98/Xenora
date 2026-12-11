// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V70_OFFLINE_CENSUS: replay every captured Slot86 shader through
//! the shader-level admission analyses (extent/decode, dynamic SMEM
//! provenance coverage, relocation, Wave64 gate) and print a deduped
//! rejection census. Requires a local capture directory produced by a
//! guest run with XENORA_PHOENIX_CAPTURE_DIR set; captures are never
//! committed. Run explicitly:
//!   V70_CAPTURE_DIR=artifacts/phoenix-shaders.XXXXXX \
//!     cargo test -p xenora-shader --test v70_offline_census -- --ignored --nocapture
use std::collections::BTreeMap;
use xenora_decoder::{Architecture, Instruction};

#[test]
#[ignore = "requires a local Slot86 capture directory (V70_CAPTURE_DIR)"]
fn v70_slot86_census() {
    if std::env::var_os("V70_CAPTURE_DIR").is_none() {
        return;
    }
    unsafe {
        std::env::set_var("XENORA_PHOENIX_V63_INTERP_M0", "1");
    }
    unsafe {
        std::env::set_var("XENORA_SLOT86_TRACE", "1");
    }
    let dir =
        std::env::var("V70_CAPTURE_DIR").unwrap_or("../../artifacts/phoenix-shaders.zUU7py".into());
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            let n = p.file_name()?.to_string_lossy().to_string();
            (n.contains("-slot86.rdna")).then_some(p)
        })
        .collect();
    paths.sort();
    println!("slot86 files: {}", paths.len());
    let mut fam = BTreeMap::<String, usize>::new();
    let mut prod_kinds = BTreeMap::<String, usize>::new();
    let mut consumer_kinds = BTreeMap::<String, usize>::new();
    for path in &paths {
        let code = std::fs::read(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let stage = if name.contains("-VS-") { "VS" } else { "PS" };
        // Production links the vertex fetch call to s_nop before extent.
        let mut code2 = code.clone();
        if let Ok(Some(at)) = xenora_shader::phoenix_v48_fetch_call(&code2) {
            code2[at..at + 4].copy_from_slice(&0xbf800000u32.to_le_bytes());
        }
        let r47 = xenora_shader::phoenix_v47_graphics_extent(&code2);
        let key47 = match &r47 {
            Ok(c) => format!("extent-ok len={}", c.len()),
            Err(e) => format!("extent:{e}"),
        };
        *fam.entry(format!("{stage} {key47}")).or_default() += 1;
        if let Ok(ext) = r47 {
            if stage == "VS" && ext.len() == 212 {
                println!(
                    "[VS212] {name} instr_at_0x8c={:?}",
                    xenora_decoder::decode(Architecture::Gfx1030, ext)
                        .ok()
                        .and_then(|d| d
                            .iter()
                            .find(|x| x.offset == 0x8c)
                            .map(|x| format!("{:?}", x.instruction)))
                );
            }
            let r66 = xenora_shader::phoenix_v66_stage_pointers(ext, true, true);
            let k66 = match &r66 {
                Ok((e, d)) => format!("stage-ok extents={} dyn={}", e.len(), d.len()),
                Err(e) => format!("stage:{e}"),
            };
            *fam.entry(format!("{stage} {k66}")).or_default() += 1;
            if let Err(e) = &r66 {
                if *e == "V66 dynamic SMEM base is a derived pointer, not an entry root" {
                    producer_report(ext, &mut prod_kinds, &name, &mut consumer_kinds);
                }
            }
            // PHOENIX_V70 coverage: dynamic transfers proven from the
            // sidecar record roots (kind-3 CBV + kind-6 sampler compact).
            {
                let txt = path.with_extension("txt");
                let mut covered = 0usize;
                let mut sites = 0usize;
                if let Ok(dec) = xenora_decoder::decode(Architecture::Gfx1030, ext) {
                    for d in &dec {
                        if matches!(
                            d.instruction,
                            Instruction::NativeScalarPointerLoadReg { .. }
                        ) {
                            sites += 1;
                        }
                    }
                }
                if sites > 0 {
                    if let Ok(text) = std::fs::read_to_string(&txt) {
                        let roots = parse_roots(&text);
                        let k3: Vec<u8> = roots
                            .iter()
                            .filter(|r| r.0 == 3 && matches!(r.2, 1 | 2))
                            .map(|r| r.4)
                            .collect();
                        let k3c: Vec<u8> = roots
                            .iter()
                            .filter(|r| r.0 == 3 && r.2 == 1)
                            .map(|r| r.4)
                            .collect();
                        let k6: Vec<u8> = roots
                            .iter()
                            .filter(|r| r.0 == 6 && matches!(r.2, 1 | 2))
                            .map(|r| r.4)
                            .collect();
                        let k6c: Vec<u8> = roots
                            .iter()
                            .filter(|r| r.0 == 6 && r.2 == 1)
                            .map(|r| r.4)
                            .collect();
                        if let Ok(v) =
                            xenora_shader::phoenix_v66_dynamic_table_loads(ext, &k3, &k3c)
                        {
                            covered += v.len();
                        }
                        if let Ok(v) =
                            xenora_shader::phoenix_v66_dynamic_table_loads(ext, &k6, &k6c)
                        {
                            covered += v.len();
                        }
                    }
                    if covered < sites {
                        println!("[UNCOVERED] {name} covered={covered} sites={sites}");
                    }
                    *fam.entry(format!("{stage} dyncover covered={covered} sites={sites}"))
                        .or_default() += 1;
                }
            }
            // Relocation replay from sidecar used records.
            {
                if let Ok(text) = std::fs::read_to_string(path.with_extension("txt")) {
                    let roots = parse_roots(&text);
                    let used = parse_used(&text);
                    let matching = |u: &(u8, u8, u32, u32, u32, u8, u8, u8)| {
                        roots
                            .iter()
                            .filter(|r| {
                                r.0 == u32::from(u.1)
                                    && r.5 == u.7
                                    && r.3 == u.3
                                    && r.1 == u.2
                                    && r.4 == u.6
                            })
                            .count()
                    };
                    let mut origins = Vec::new();
                    let mut compact: Vec<u8> = Vec::new();
                    for u in &used {
                        if u.1 != 3 || !matches!(u.0, 0 | 1 | 2) {
                            continue;
                        }
                        if matching(u) != 1 {
                            continue;
                        }
                        let root = roots
                            .iter()
                            .find(|r| {
                                r.0 == 3 && r.5 == u.7 && r.3 == u.3 && r.1 == u.2 && r.4 == u.6
                            })
                            .unwrap();
                        origins.push(xenora_shader::PhoenixV50DescriptorOrigin {
                            base: root.4,
                            byte_offset: u.2 * 4,
                            words: u.5,
                        });
                        if root.2 == 1 && !compact.contains(&root.4) {
                            compact.push(root.4);
                        }
                    }
                    if !origins.is_empty() || !used.is_empty() {
                        match xenora_shader::phoenix_v58_descriptor_origins(ext, &origins, &compact)
                        {
                            Ok(_) => *fam.entry(format!("{stage} relocate-ok")).or_default() += 1,
                            Err(e) => {
                                *fam.entry(format!("{stage} relocate:{e}")).or_default() += 1;
                                println!(
                                    "[RELOCFAIL] {name} {e} origins={origins:?} compact={compact:?}"
                                );
                            }
                        }
                    }
                }
            }
            if stage == "PS" {
                if let Ok(dec) = xenora_decoder::decode(Architecture::Gfx1030, ext) {
                    if let Some(d) = dec.iter().find(|x| x.offset == 0x70) {
                        let kind = format!("{:?}", d.instruction);
                        let kind = kind
                            .split(' ')
                            .next()
                            .unwrap_or("?")
                            .split('{')
                            .next()
                            .unwrap_or("?")
                            .to_string();
                        *fam.entry(format!("PS@0x70 {kind}")).or_default() += 1;
                    }
                }
            }
            let r33 = xenora_shader::phoenix_v33b_graphics_code(ext, false);
            if let Err(e) = &r33 {
                *fam.entry(format!("{stage} v33b:{e}")).or_default() += 1;
                println!("[GATEFAIL] {name}");
            }
        } else {
            let (ok, bad) = xenora_shader::phoenix_v52_census(&code);
            println!(
                "[CENSUS-EXTENT-FAIL] {name} len={} decoded_ok={ok} first_bad={:?}",
                code.len(),
                bad.first()
            );
        }
    }
    for (k, v) in &fam {
        println!("[FAM] {v}x {k}");
    }
    for (k, v) in &prod_kinds {
        println!("[PROD] {v}x {k}");
    }
    for (k, v) in &consumer_kinds {
        println!("[CONSUMER] {v}x {k}");
    }
}

/// Parse (kind, table_offset_dwords, words, register, user_data, root_slot)
/// tuples from a capture sidecar's roots list, in field order.
fn parse_roots(text: &str) -> Vec<(u32, u32, u32, u32, u8, u8)> {
    let Some(start) = text.find("roots=[") else {
        return Vec::new();
    };
    let rest = &text[start + 7..];
    let Some(end) = rest.find("] used=") else {
        return Vec::new();
    };
    let body = &rest[..end];
    let nums: Vec<u32> = body
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|t| !t.is_empty() && *t != "-")
        .filter_map(|t| t.parse::<i64>().ok())
        .map(|v| v as u32)
        .collect();
    nums.chunks_exact(6)
        .map(|c| (c[0], c[1], c[2], c[3], c[4] as u8, c[5] as u8))
        .collect()
}

/// Parse (kind, root_kind, table_offset_dwords, register, stride,
/// descriptor_words, user_data, root_slot) from a sidecar used list.
fn parse_used(text: &str) -> Vec<(u8, u8, u32, u32, u32, u8, u8, u8)> {
    let Some(start) = text.find("used=[") else {
        return Vec::new();
    };
    let rest = &text[start + 6..];
    let Some(end) = rest.rfind(']') else {
        return Vec::new();
    };
    let body = &rest[..end];
    let nums: Vec<u32> = body
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|t| !t.is_empty() && *t != "-")
        .filter_map(|t| t.parse::<i64>().ok())
        .map(|v| v as u32)
        .collect();
    nums.chunks_exact(8)
        .map(|c| {
            (
                c[0] as u8, c[1] as u8, c[2], c[3], c[4], c[5] as u8, c[6] as u8, c[7] as u8,
            )
        })
        .collect()
}

fn producer_report(
    ext: &[u8],
    kinds: &mut BTreeMap<String, usize>,
    name: &str,
    consumers: &mut BTreeMap<String, usize>,
) {
    let Ok(dec) = xenora_decoder::decode(Architecture::Gfx1030, ext) else {
        return;
    };
    // per-sgpr history of writers since program start
    let mut hist: [Vec<String>; 256] = std::array::from_fn(|_| Vec::new());
    let mut shown = 0;
    for (idx, d) in dec.iter().enumerate() {
        if let Instruction::NativeScalarPointerLoadReg {
            base,
            dst,
            soffset,
            offset,
            dwords,
        } = d.instruction
        {
            // first consumer of dst base afterwards
            let mut consumer = "none".to_string();
            for c in &dec[idx + 1..] {
                let hit = match c.instruction {
                    Instruction::ScalarBufferLoad { resource, .. } if resource == dst => {
                        Some("s_buffer_load(CBV)")
                    }
                    Instruction::BufferLoad { resource, .. } if resource == dst => {
                        Some("buffer_load(CBV-quad)")
                    }
                    Instruction::ImageSampleLz { sampler, .. }
                    | Instruction::ImageSampleL { sampler, .. }
                        if sampler == dst =>
                    {
                        Some("image sampler")
                    }
                    Instruction::NativeImageSample2d { sampler, .. } if sampler == dst => {
                        Some("image sampler")
                    }
                    Instruction::ImageSampleLz { resource, .. }
                    | Instruction::ImageSampleL { resource, .. }
                    | Instruction::NativeImageSample2d { resource, .. }
                        if resource == dst =>
                    {
                        Some("image resource")
                    }
                    _ => None,
                };
                if let Some(h) = hit {
                    consumer = h.to_string();
                    break;
                }
                // scalar-data use of any dst word?
                let uses = |src: xenora_decoder::VectorSource| matches!(src, xenora_decoder::VectorSource::Scalar(r) if r >= dst && r < dst + dwords);
                let data_use = match c.instruction {
                    Instruction::VectorUnary { src, .. } => uses(src),
                    Instruction::MoveB32 { src, .. } => uses(src),
                    Instruction::VectorAlu { src0, .. } => uses(src0),
                    _ => false,
                };
                if data_use {
                    consumer = "scalar-data".to_string();
                    break;
                }
            }
            *consumers
                .entry(format!("{consumer} dwords={dwords}"))
                .or_default() += 1;
            let b = base as usize;
            let lo = hist[b].last().cloned().unwrap_or_else(|| "entry".into());
            let hi = hist[b + 1]
                .last()
                .cloned()
                .unwrap_or_else(|| "entry".into());
            let key = format!("lo={} hi={}", summarize(&lo), summarize(&hi));
            *kinds.entry(key).or_default() += 1;
            if shown < 40 {
                shown += 1;
                println!(
                    "[PROD-SITE] {name} @{:#x} base=s{b} dst=s{dst}x{dwords} soff=s{soffset} imm={offset}\n  lo-hist: {}\n  hi-hist: {}",
                    d.offset,
                    hist[b].join(" | "),
                    hist[b + 1].join(" | ")
                );
            }
        }
        if let Some((dst, n)) = classify_write(d.instruction) {
            for r in dst as usize..(dst as usize + n as usize).min(256) {
                hist[r].push(format!("@{:#x} {:?}", d.offset, d.instruction));
            }
        }
    }
}

fn summarize(s: &str) -> String {
    // strip operands after first space-ish, keep variant+op
    let t = s.split('@').nth(1).unwrap_or(s);
    let t = t.trim();
    // keep up to first '{' or ','
    let cut = t.find(|c| c == '{' || c == ',').unwrap_or(t.len().min(48));
    t[..cut.min(t.len())].to_string()
}

fn classify_write(ins: Instruction) -> Option<(u8, u8)> {
    use Instruction::*;
    Some(match ins {
        ScalarPointerLoad { dst, dwords, .. }
        | NativeScalarPointerLoadReg { dst, dwords, .. }
        | ScalarBufferLoad { dst, dwords, .. } => (dst, dwords),
        NativeMaskPair { dst, .. } | NativeMaskLogic { dst, .. } => (dst, 2),
        NativeReadLane { dst, .. }
        | ScalarUnary { dst, .. }
        | ScalarAlu { dst, .. }
        | ScalarImmediate { dst, .. } => (dst, 1),
        VectorCarryVop3 { sdst, .. }
        | VectorCompareVop3 { sdst, .. }
        | VectorCompareVop3Pair { sdst, .. } => (sdst, 2),
        _ => return None,
    })
}
