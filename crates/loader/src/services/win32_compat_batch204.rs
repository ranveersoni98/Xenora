// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest-only self-relative SECURITY_DESCRIPTOR serialization. No host access checks.
use super::ServicesState;
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::sync::Arc;

fn sid(text: &str) -> Result<Vec<u8>, u32> {
    let text = match text {
        "WD" => "S-1-1-0",
        "SY" => "S-1-5-18",
        "LS" => "S-1-5-19",
        "NS" => "S-1-5-20",
        "BA" => "S-1-5-32-544",
        "BU" => "S-1-5-32-545",
        "BG" => "S-1-5-32-546",
        "AU" => "S-1-5-11",
        "AN" => "S-1-5-7",
        "IU" => "S-1-5-4",
        "SU" => "S-1-5-6",
        "NU" => "S-1-5-2",
        "CO" => "S-1-3-0",
        "CG" => "S-1-3-1",
        "RC" => "S-1-5-12",
        other => other,
    };
    let mut fields = text.split('-');
    if fields.next() != Some("S") || fields.next() != Some("1") {
        return Err(1337);
    }
    let auth = fields.next().ok_or(1337u32)?;
    let a = if let Some(hex) = auth.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        auth.parse::<u64>()
    }
    .map_err(|_| 1337u32)?;
    if a > 0xffff_ffff_ffff {
        return Err(1337);
    }
    let sub: Vec<u32> = fields
        .map(|x| x.parse::<u32>().map_err(|_| 1337u32))
        .collect::<Result<_, _>>()?;
    if sub.len() > 15 {
        return Err(1337);
    }
    let mut out = vec![1, sub.len() as u8];
    out.extend_from_slice(&a.to_be_bytes()[2..]);
    for n in sub {
        out.extend_from_slice(&n.to_le_bytes());
    }
    Ok(out)
}
fn pairs(text: &str, table: &[(&str, u32)]) -> Result<u32, u32> {
    if !text.is_ascii() || text.len() % 2 != 0 {
        return Err(1336);
    }
    let mut v = 0;
    for i in (0..text.len()).step_by(2) {
        let Some((_, bits)) = table.iter().find(|(k, _)| *k == &text[i..i + 2]) else {
            return Err(50);
        };
        v |= *bits;
    }
    Ok(v)
}
fn rights(text: &str) -> Result<u32, u32> {
    if let Some(hex) = text.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).map_err(|_| 1336);
    }
    if !text.is_empty() && text.bytes().all(|x| x.is_ascii_digit()) {
        return text.parse::<u32>().map_err(|_| 1336);
    }
    if text.is_empty() {
        return Err(1336);
    }
    pairs(
        text,
        &[
            ("GA", 0x10000000),
            ("GR", 0x80000000),
            ("GW", 0x40000000),
            ("GX", 0x20000000),
            ("RC", 0x20000),
            ("SD", 0x10000),
            ("WD", 0x40000),
            ("WO", 0x80000),
            ("FA", 0x1f01ff),
            ("FR", 0x120089),
            ("FW", 0x120116),
            ("FX", 0x1200a0),
            ("KA", 0xf003f),
            ("KR", 0x20019),
            ("KW", 0x20006),
            ("KX", 0x20019),
            ("CC", 1),
            ("DC", 2),
            ("LC", 4),
            ("SW", 8),
            ("RP", 16),
            ("WP", 32),
            ("DT", 64),
            ("LO", 128),
            ("CR", 256),
        ],
    )
}
fn dacl(mut text: &str) -> Result<(u16, Vec<u8>), u32> {
    let mut control = 4u16;
    while !text.is_empty() && !text.starts_with('(') {
        if let Some(rest) = text.strip_prefix("AR") {
            control |= 0x100;
            text = rest;
        } else if let Some(rest) = text.strip_prefix("AI") {
            control |= 0x400;
            text = rest;
        } else if let Some(rest) = text.strip_prefix('P') {
            control |= 0x1000;
            text = rest;
        } else {
            return Err(50);
        }
    }
    let mut out = vec![2, 0, 0, 0, 0, 0, 0, 0];
    let mut count = 0u16;
    while !text.is_empty() {
        let rest = text.strip_prefix('(').ok_or(1336u32)?;
        let close = rest.find(')').ok_or(1336u32)?;
        let fields: Vec<&str> = rest[..close].split(';').collect();
        if fields.len() != 6 || !fields[3].is_empty() || !fields[4].is_empty() {
            return Err(50);
        }
        let kind = match fields[0] {
            "A" => 0,
            "D" => 1,
            _ => return Err(50),
        };
        let flags = pairs(
            fields[1],
            &[("OI", 1), ("CI", 2), ("NP", 4), ("IO", 8), ("ID", 16)],
        )? as u8;
        let mask = rights(fields[2])?;
        let trustee = sid(fields[5])?;
        let size = (8 + trustee.len()) as u16;
        if out.len() + usize::from(size) > u16::MAX as usize || count >= 256 {
            return Err(1336);
        }
        out.extend_from_slice(&[kind, flags]);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&mask.to_le_bytes());
        out.extend_from_slice(&trustee);
        count += 1;
        text = &rest[close + 1..];
    }
    let size = out.len() as u16;
    out[2..4].copy_from_slice(&size.to_le_bytes());
    out[4..6].copy_from_slice(&count.to_le_bytes());
    Ok((control, out))
}
fn descriptor(text: &str) -> Result<Vec<u8>, u32> {
    if text.is_empty() || !text.is_ascii() {
        return Err(87);
    }
    let b = text.as_bytes();
    let mut sections = Vec::new();
    let mut depth = 0u32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' => depth = depth.checked_add(1).ok_or(87u32)?,
            b')' => depth = depth.checked_sub(1).ok_or(87u32)?,
            _ => {}
        }
        if depth == 0
            && i + 1 < b.len()
            && b[i + 1] == b':'
            && matches!(b[i], b'O' | b'G' | b'D' | b'S')
        {
            sections.push((b[i], i));
            i += 1;
        }
        i += 1;
    }
    if depth != 0 || sections.first().map(|x| x.1) != Some(0) {
        return Err(87);
    }
    let mut out = vec![0u8; 20];
    out[0] = 1;
    let mut control = 0x8000u16;
    let mut seen = 0u8;
    for (n, &(kind, start)) in sections.iter().enumerate() {
        let end = sections.get(n + 1).map_or(text.len(), |x| x.1);
        let value = &text[start + 2..end];
        let (bit, slot, data) = match kind {
            b'O' => (1, 4, sid(value)?),
            b'G' => (2, 8, sid(value)?),
            b'D' => {
                let (c, a) = dacl(value)?;
                control |= c;
                (4, 16, a)
            }
            _ => return Err(50),
        };
        if seen & bit != 0 {
            return Err(87);
        }
        seen |= bit;
        let offset = out.len() as u32;
        out[slot..slot + 4].copy_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&data);
    }
    out[2..4].copy_from_slice(&control.to_le_bytes());
    Ok(out)
}
fn read(m: &GuestMemory, p: u64) -> Result<String, u32> {
    if p == 0 {
        return Err(87);
    }
    let mut units = Vec::new();
    for i in 0..16384u64 {
        let address = p.checked_add(i * 2).ok_or(87u32)?;
        let v = m.read_u16(address).map_err(|_| 998u32)?;
        if v == 0 {
            return String::from_utf16(&units).map_err(|_| 87u32);
        }
        units.push(v);
    }
    Err(87)
}
pub(super) fn register(r: &mut ImportRegistry, s: &Arc<ServicesState>) {
    let st = Arc::clone(s);
    r.register_with_status(
        "advapi32.dll",
        "ConvertStringSecurityDescriptorToSecurityDescriptorW",
        ServiceStatus::Partial,
        move |a, c, m| {
            if a.rdx as u32 != 1 {
                return st.fail(c.gs_base, 1305, 0);
            }
            if a.r8 == 0 || !m.can_write(a.r8, 8) || (a.r9 != 0 && !m.can_write(a.r9, 4)) {
                return st.fail(c.gs_base, 87, 0);
            }
            if a.r9 != 0 && a.r8.abs_diff(a.r9) < 8 {
                return st.fail(c.gs_base, 87, 0);
            }
            let bytes = match read(m, a.rcx).and_then(|v| descriptor(&v)) {
                Ok(v) => v,
                Err(e) => return st.fail(c.gs_base, e, 0),
            };
            let Ok(p) = m.map_heap_allocation(PROCESS_HEAP, bytes.len()) else {
                return st.fail(c.gs_base, 8, 0);
            };
            let result = m.write_bytes(p, &bytes).and_then(|_| {
                if a.r9 != 0 {
                    m.write_u32(a.r9, bytes.len() as u32)?;
                }
                m.write_u64(a.r8, p)
            });
            if let Err(e) = result {
                m.release_heap_allocation(PROCESS_HEAP, p);
                return Err(ExitReason::MemoryFault(e));
            }
            Ok(1)
        },
    );
    let _ = r.try_alias(
        "api-ms-win-security-sddl-l1-1-0.dll",
        "advapi32.dll",
        "ConvertStringSecurityDescriptorToSecurityDescriptorW",
    );
}
