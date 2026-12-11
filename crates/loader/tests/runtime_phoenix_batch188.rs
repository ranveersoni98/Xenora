// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
use xenora_loader::cpu::ExitReason;
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const SYMBOL: &str = "_o___stdio_common_vswprintf";
const IMPORTS: &[(&str, &str)] = &[(P, SYMBOL)];
const FORMAT: u64 = SCRATCH;
const OUT: u64 = SCRATCH + 0x100;
const VA: u64 = SCRATCH + 0x400;
const STRING: u64 = SCRATCH + 0x500;
fn format(g: &mut Guest, value: &str) {
    for (i, u) in value.encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(FORMAT + 2 * i as u64, u).unwrap();
    }
}
fn assert_text(g: &Guest, expected: &str) {
    for (i, u) in expected.encode_utf16().chain([0]).enumerate() {
        assert_eq!(g.memory.read_u16(OUT + 2 * i as u64).unwrap(), u);
    }
}
#[test]
fn legacy_wide_integer_and_narrow_string() {
    let mut g = Guest::new(IMPORTS, &[]);
    format(&mut g, "sample:%d:%d:%hs");
    g.memory.write_bytes(STRING, b"fixture\0").unwrap();
    g.memory.write_u64(VA, 123).unwrap();
    g.memory.write_u64(VA + 8, (-45i32) as u32 as u64).unwrap();
    g.memory.write_u64(VA + 16, STRING).unwrap();
    let expected = "sample:123:-45:fixture";
    assert_eq!(
        g.call(SYMBOL, &[0x1d, OUT, 259, FORMAT, 0, VA]),
        expected.len() as u64
    );
    assert_text(&g, expected);
}
#[test]
fn legacy_far_and_near_integer_modifiers() {
    let mut g = Guest::new(IMPORTS, &[]);
    format(&mut g, "%Fd:%Nd");
    g.memory.write_u64(VA, 42).unwrap();
    g.memory.write_u64(VA + 8, 7).unwrap();
    assert_eq!(g.call(SYMBOL, &[0x1d, OUT, 32, FORMAT, 0, VA]), 4);
    assert_text(&g, "42:7");
}
#[test]
fn legacy_unknown_flags_and_unimplemented_conversion_refused() {
    for (options, fmt) in [(0x5d, "%d"), (0x1d, "%f"), (0x08, "%s")] {
        let mut g = Guest::new(IMPORTS, &[]);
        format(&mut g, fmt);
        g.memory.write_u16(OUT, 0x1234).unwrap();
        let (_, reason) = g.run(SYMBOL, &[options, OUT, 32, FORMAT, 0, VA]);
        assert!(matches!(reason, ExitReason::IllegalInstruction(254)));
        assert_eq!(g.memory.read_u16(OUT).unwrap(), 0x1234);
    }
}
