// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH, import_slot, routine};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{
    ImportRegistry,
    cpu::{ExitReason, Register},
    imports::ServiceStatus,
};
const MATH: &str = "api-ms-win-crt-math-l1-1-0.dll";
const ENV: &str = "api-ms-win-core-processenvironment-l1-1-0.dll";
const TARGETS: &[(&str, &str)] = &[
    (MATH, "_dclass"),
    (MATH, "_ldclass"),
    (MATH, "_dsign"),
    (ENV, "GetCurrentDirectoryW"),
    (ENV, "SetCurrentDirectoryW"),
    ("api-ms-win-core-shlwapi-legacy-l1-1-0.dll", "PathIsUNCW"),
    (
        "api-ms-win-core-realtime-l1-1-1.dll",
        "QueryInterruptTimePrecise",
    ),
    ("api-ms-win-core-file-l1-1-0.dll", "DeleteFileA"),
];
fn put(g: &mut Guest, p: u64, s: &str) {
    let b: Vec<u8> = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    g.memory.write_bytes(p, &b).unwrap();
}
#[test]
fn all_eight_bindings() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    for &(m, s) in TARGETS {
        assert!(
            r.binding(m, s)
                .is_some_and(|d| d.status != ServiceStatus::Stub),
            "{m}!{s}"
        );
    }
}
#[test]
fn fp_win64_xmm0_classification() {
    const F: &[(&str, &str)] = &[(MATH, "_dclass"), (MATH, "_ldclass"), (MATH, "_dsign")];
    let cases: [(u64, u16, u16); 7] = [
        (0, 0, 0),
        (1, 0xfffe, 0),
        (1.0f64.to_bits(), 0xffff, 0),
        ((-0.0f64).to_bits(), 0, 0x8000),
        (f64::INFINITY.to_bits(), 1, 0),
        (f64::NEG_INFINITY.to_bits(), 1, 0x8000),
        (0x7ff8_0000_0000_0001, 2, 0),
    ];
    let mut routines = Vec::new();
    let mut expect = Vec::new();
    for (bits, class, sign) in cases {
        for i in 0..3 {
            let mut c = vec![0x48, 0xb8];
            c.extend(bits.to_le_bytes()); // mov rax,imm64
            c.extend([0x66, 0x48, 0x0f, 0x6e, 0xc0]); // movq xmm0,rax
            c.extend([0x49, 0xbb]);
            c.extend(import_slot(F, i).to_le_bytes()); // mov r11,slot
            c.extend([0x41, 0xff, 0x13, 0xf4]); // call [r11]; hlt
            routines.push(c);
            expect.push(if i == 2 { sign } else { class });
        }
    }
    let mut g = Guest::new(F, &routines);
    for (i, e) in expect.into_iter().enumerate() {
        let (cpu, exit) = g.execute(routine(i), 10000);
        assert_eq!(exit, ExitReason::Halt, "case {i}");
        assert_eq!(cpu.get(Register::Rax) as u16, e, "case {i}");
    }
}
#[test]
fn directories_and_unc() {
    const F: &[(&str, &str)] = &[
        (ENV, "GetCurrentDirectoryW"),
        (ENV, "SetCurrentDirectoryW"),
        ("kernel32.dll", "CreateDirectoryW"),
        ("kernel32.dll", "GetLastError"),
        ("api-ms-win-core-shlwapi-legacy-l1-1-0.dll", "PathIsUNCW"),
    ];
    let mut g = Guest::new(F, &[]);
    let p = SCRATCH;
    let out = p + 512;
    assert_eq!(g.call("GetCurrentDirectoryW", &[0, 0]), 4);
    g.memory.write_u16(out, 0xaaaa).unwrap();
    assert_eq!(g.call("GetCurrentDirectoryW", &[2, out]), 4);
    assert_eq!(g.u16_at(out), 0xaaaa);
    assert_eq!(g.call("GetCurrentDirectoryW", &[4, out]), 3);
    assert_eq!(g.u16_at(out), b'c' as u16);
    put(&mut g, p, "c:\\batch196");
    assert_eq!(g.call("CreateDirectoryW", &[p, 0]), 1);
    assert_eq!(g.call("SetCurrentDirectoryW", &[p]), 1);
    assert_eq!(g.call("GetCurrentDirectoryW", &[64, out]), 11);
    assert_eq!(g.u16_at(out + 6), b'b' as u16);
    put(&mut g, p, "missing");
    assert_eq!(g.call("SetCurrentDirectoryW", &[p]), 0);
    assert_eq!(g.error(), 3);
    put(&mut g, p, "\\\\server\\share");
    assert_eq!(g.call("PathIsUNCW", &[p]), 1);
    put(&mut g, p, "c:\\");
    assert_eq!(g.call("PathIsUNCW", &[p]), 0);
    assert_eq!(g.call("SetCurrentDirectoryW", &[p]), 1);
}
#[test]
fn interrupt_time_is_monotonic_and_in_100ns_units() {
    const F: &[(&str, &str)] = &[(
        "api-ms-win-core-realtime-l1-1-1.dll",
        "QueryInterruptTimePrecise",
    )];
    let mut g = Guest::new(F, &[]);
    let p = SCRATCH;
    g.call("QueryInterruptTimePrecise", &[p]);
    assert_eq!(g.u64_at(p), 0);
    g.state.clock.sleep(12345);
    g.call("QueryInterruptTimePrecise", &[p]);
    assert_eq!(g.u64_at(p), 12345);
}
#[test]
fn delete_file_a_uses_guest_drive() {
    const F: &[(&str, &str)] = &[
        ("api-ms-win-core-file-l1-1-0.dll", "DeleteFileA"),
        ("api-ms-win-core-file-l1-1-0.dll", "CreateFileA"),
        ("kernel32.dll", "CloseHandle"),
        ("kernel32.dll", "GetLastError"),
    ];
    let mut g = Guest::new(F, &[]);
    let p = SCRATCH;
    g.memory.write_bytes(p, b"c:\\batch196.txt\0").unwrap();
    let h = g.call("CreateFileA", &[p, 0x40000000, 0, 0, 2, 0x80, 0]);
    assert_ne!(h, u64::MAX);
    assert_ne!(h, 0);
    assert_eq!(g.call("DeleteFileA", &[p]), 0);
    assert_eq!(g.error(), 32);
    assert_eq!(g.call("CloseHandle", &[h]), 1);
    assert_eq!(g.call("DeleteFileA", &[p]), 1);
    assert_eq!(g.call("DeleteFileA", &[p]), 0);
    assert_eq!(g.error(), 2);
}
