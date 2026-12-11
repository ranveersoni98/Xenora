// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const API: &str = "ConvertStringSecurityDescriptorToSecurityDescriptorW";
const CALLS: &[(&str, &str)] = &[
    ("api-ms-win-security-sddl-l1-1-0.dll", API),
    ("kernel32.dll", "GetLastError"),
];
fn wide(g: &mut Guest, p: u64, s: &str) {
    let b: Vec<u8> = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p, &b).unwrap();
}
#[test]
fn descriptor_layout() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    wide(&mut g, p, "O:SYG:BAD:P(D;;GW;;;WD)(A;;GR;;;AU)");
    assert_eq!(g.call(API, &[p, 1, p + 512, p + 520]), 1);
    let q = g.u64_at(p + 512);
    assert_ne!(q, 0);
    assert_eq!(g.u16_at(q), 1);
    assert_eq!(g.u16_at(q + 2), 0x9004);
    let owner = q + g.u32_at(q + 4) as u64;
    assert_eq!(g.u32_at(owner + 8), 18);
    let group = q + g.u32_at(q + 8) as u64;
    assert_eq!(g.u32_at(group + 12), 544);
    let d = q + g.u32_at(q + 16) as u64;
    assert_eq!(g.u16_at(d + 4), 2);
    assert_eq!(g.u32_at(d + 12), 0x40000000);
    assert_eq!(g.u32_at(d + 32), 0x80000000);
    assert_eq!(g.u32_at(p + 520), 96);
}
#[test]
fn bad_input_and_empty_acl() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    g.memory.write_u64(p + 512, 0x1234).unwrap();
    wide(&mut g, p, "D:(A;;GA;;;BOGUS)");
    assert_eq!(g.call(API, &[p, 1, p + 512, p + 520]), 0);
    assert_eq!(g.error(), 1337);
    assert_eq!(g.u64_at(p + 512), 0x1234);
    wide(&mut g, p, "S:(AU;SA;GA;;;WD)");
    assert_eq!(g.call(API, &[p, 1, p + 512, p + 520]), 0);
    assert_eq!(g.error(), 50);
    wide(&mut g, p, "D:");
    assert_eq!(g.call(API, &[p, 1, p + 512, p + 520]), 1);
    let q = g.u64_at(p + 512);
    assert_eq!(g.u16_at(q + 2), 0x8004);
    assert_eq!(g.u32_at(q + 16), 20);
    assert_eq!(g.u16_at(q + 24), 0);
    assert_eq!(g.u32_at(p + 520), 28);
}
