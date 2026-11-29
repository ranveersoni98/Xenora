// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-wide-basic-iostream-ctor/build.sh
//! artifacts/msvc-wide-basic-iostream-ctor`. Each guest is compiled independently
//! for Microsoft's x64 C++ ABI without vendor headers or binaries. The original
//! guests check the exact decorated wide constructor and destructor, the
//! initialized x64 fields, guest-owned virtual-table words, storage reuse,
//! locale ownership and explicit refusals. The service-level checks assert
//! Win64 nonvolatile-register preservation through the shared harness.
//!
//! Field offsets follow the pinned public Microsoft STL sources at commit
//! 0cabaf3c7e0a73fe3040aabce40cd8833e80392b:
//! <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/ios>
//! and <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/istream>.
//! The shared classic-locale objects and local execution results are Xenora
//! facts, not claims about a Windows or Xbox host.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use support::{Guest, SCRATCH};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const MSVCP: &str = "msvcp140.dll";
const KERNEL32: &str = "kernel32.dll";
const CTOR: &str = "??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z";
const DTOR: &str = "??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, CTOR),
    (MSVCP, DTOR),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
];

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-wide-basic-iostream-ctor/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "msvc-wide-basic-iostream-ctor-{}",
        std::process::id()
    ));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native wide basic_iostream fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

fn run_image(directory: &Path, name: &str, expected: ExitReason) {
    let bytes = fs::read(directory.join(name)).expect("read the compiled guest image");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let result = run_synthetic_startup(
        &bytes,
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .expect("the original guest starts");
    assert_eq!(result.execution.exit_reason, expected, "{name}");
}

fn fill_object(guest: &mut Guest) {
    for index in 0..16 {
        guest
            .memory
            .write_u64(SCRATCH + index * 8, 0xA5A500000000 + index)
            .unwrap();
    }
}

#[test]
fn microsoft_x64_wide_basic_iostream_lifecycle_is_bounded() {
    let directory = build_fixture();

    run_image(
        &directory,
        "wide-basic-iostream-ctor-NORMAL.exe",
        ExitReason::ProcessExit(0),
    );
    for (name, expected) in [
        ("wide-basic-iostream-ctor-FAULT_CONSTRUCT.exe", None),
        ("wide-basic-iostream-ctor-FAULT_DESTROY.exe", None),
        (
            "wide-basic-iostream-ctor-UNSUPPORTED_STANDARD.exe",
            Some(LIMIT),
        ),
        ("wide-basic-iostream-ctor-UNSUPPORTED_TIDY.exe", Some(LIMIT)),
    ] {
        let bytes = fs::read(directory.join(name)).expect("read the compiled guest image");
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let result = run_synthetic_startup(
            &bytes,
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry,
            2_000_000,
        )
        .expect("the control guest starts");
        match expected {
            Some(reason) => assert_eq!(result.execution.exit_reason, reason, "{name}"),
            None => assert!(
                matches!(result.execution.exit_reason, ExitReason::MemoryFault(_)),
                "{name}: {:?}",
                result.execution.exit_reason
            ),
        }
    }

    fs::remove_dir_all(&directory).expect("remove generated fixture images");
}

#[test]
fn wide_basic_iostream_services_keep_windows_x64_register_and_memory_invariants() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let object = SCRATCH;
    let buffer = SCRATCH + 0x400;

    // The constructor zeroes gcount and the shared basic_ios data but leaves
    // the guest-owned vtable, vbtable and vtordisp words untouched.
    fill_object(&mut guest);
    assert_eq!(guest.call(CTOR, &[object, buffer]), object);
    for offset in [0, 16, 24, 32] {
        assert_eq!(
            guest.u64_at(object + offset),
            0xA5A500000000 + offset / 8,
            "guest-owned offset {offset}"
        );
    }
    assert_eq!(guest.u32_at(object + 28), 0xA5A5, "vtordisp");
    assert_eq!(guest.u64_at(object + 8), 0);
    assert_eq!(guest.u64_at(object + 40), 0);
    assert_eq!(guest.u32_at(object + 48), 0);
    assert_eq!(guest.u32_at(object + 52), 0);
    assert_eq!(guest.u32_at(object + 56), 0x0201);
    assert_eq!(guest.u32_at(object + 60), 0);
    assert_eq!(guest.u64_at(object + 64), 6);
    assert_eq!(guest.u64_at(object + 72), 0);
    assert_eq!(guest.u64_at(object + 80), 0);
    assert_eq!(guest.u64_at(object + 88), 0);
    let locale = guest.u64_at(object + 96);
    assert_ne!(locale, 0);
    assert_eq!(guest.u64_at(object + 104), buffer);
    assert_eq!(guest.u64_at(object + 112), 0);
    assert_eq!(guest.u16_at(object + 120), 0x20);
    assert_eq!(
        guest.u64_at(object + 120),
        0x0000_A5A5_0000_0020,
        "only the two-byte wide fill member is initialized"
    );
    let heap = guest.call("GetProcessHeap", &[]);
    assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    assert_eq!(guest.call(DTOR, &[object]), 0);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);

    // A null stream buffer sets badbit without touching gcount's neighbours.
    fill_object(&mut guest);
    assert_eq!(guest.call(CTOR, &[object, 0]), object);
    assert_eq!(guest.u32_at(object + 48), 4);
    assert_eq!(guest.u64_at(object + 104), 0);
    assert_eq!(guest.call(DTOR, &[object]), 0);
}
