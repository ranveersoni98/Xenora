// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-basic-istream-ctor/build.sh
//! artifacts/msvc-basic-istream-ctor`. Each guest is compiled independently
//! for Microsoft's x64 C++ ABI without vendor headers or binaries. The
//! original guests check the exact decorated constructor and destructor, the
//! initialized x64 fields, guest-owned virtual-table words, storage reuse,
//! locale ownership and explicit refusals. The service-level checks assert
//! Win64 nonvolatile-register preservation through the shared harness.
//!
//! Constructor calls pass the hidden trailing most-derived integer argument
//! the Microsoft x64 compiler emits, and inherited construction (a zero
//! hidden argument) is an explicit refusal.
//!
//! Field offsets follow the pinned public Microsoft STL sources at commit
//! 0cabaf3c7e0a73fe3040aabce40cd8833e80392b:
//! <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/istream>.
//! The synthetic locale token and local execution results are Xenora facts,
//! not claims about a Windows or Xbox host.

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
const CTOR: &str = "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z";
const DTOR: &str = "??_D?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAXXZ";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, CTOR),
    (MSVCP, DTOR),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
];

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-basic-istream-ctor/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-basic-istream-ctor-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native basic_istream fixture builder");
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
fn microsoft_x64_basic_istream_lifecycle_is_bounded() {
    let directory = build_fixture();

    run_image(
        &directory,
        "basic-istream-ctor-NORMAL.exe",
        ExitReason::ProcessExit(0),
    );
    for (name, expected) in [
        ("basic-istream-ctor-FAULT_CONSTRUCT.exe", None),
        ("basic-istream-ctor-FAULT_DESTROY.exe", None),
        ("basic-istream-ctor-UNSUPPORTED_STANDARD.exe", Some(LIMIT)),
        ("basic-istream-ctor-UNSUPPORTED_INHERITED.exe", Some(LIMIT)),
        ("basic-istream-ctor-UNSUPPORTED_TIDY.exe", Some(LIMIT)),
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
fn basic_istream_services_keep_windows_x64_register_and_memory_invariants() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let object = SCRATCH;
    let buffer = SCRATCH + 0x400;

    // The constructor zeroes only gcount and the single virtual basic_ios
    // base's data. The vbtable, the caller padding/vtordisp word at 16 and
    // the virtual base's vtable remain guest owned; the second vbtable of
    // basic_iostream does not exist.
    fill_object(&mut guest);
    assert_eq!(guest.call(CTOR, &[object, buffer, 0, 1]), object);
    for offset in [0, 16, 24] {
        assert_eq!(
            guest.u64_at(object + offset),
            0xA5A500000000 + offset / 8,
            "guest-owned offset {offset}"
        );
    }
    assert_eq!(guest.u64_at(object + 8), 0);
    assert_eq!(guest.u64_at(object + 32), 0);
    assert_eq!(guest.u32_at(object + 40), 0);
    assert_eq!(guest.u32_at(object + 44), 0);
    assert_eq!(guest.u32_at(object + 48), 0x0201);
    assert_eq!(guest.u32_at(object + 52), 0);
    assert_eq!(guest.u64_at(object + 56), 6);
    assert_eq!(guest.u64_at(object + 64), 0);
    assert_eq!(guest.u64_at(object + 72), 0);
    assert_eq!(guest.u64_at(object + 80), 0);
    let locale = guest.u64_at(object + 88);
    assert_ne!(locale, 0);
    assert_eq!(guest.u64_at(object + 96), buffer);
    assert_eq!(guest.u64_at(object + 104), 0);
    assert_eq!(guest.u64_at(object + 112), 0x20);
    let heap = guest.call("GetProcessHeap", &[]);
    assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    assert_eq!(guest.call(DTOR, &[object]), 0);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);

    // A null stream buffer sets badbit without touching gcount's neighbours.
    fill_object(&mut guest);
    assert_eq!(guest.call(CTOR, &[object, 0, 0, 1]), object);
    assert_eq!(guest.u32_at(object + 40), 4);
    assert_eq!(guest.u64_at(object + 96), 0);
    assert_eq!(guest.call(DTOR, &[object]), 0);

    // Invalid objects fault rather than mutating an unmapped address.
    assert!(matches!(
        guest.fails(CTOR, &[u64::MAX, 0, 0, 1]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(DTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));

    // Standard-stream registration, inherited construction and owned cleanup
    // state stay explicit refusals instead of silently skipping an object
    // Xenora does not own.
    fill_object(&mut guest);
    assert_eq!(guest.fails(CTOR, &[object, 0, 1, 1]), LIMIT);
    fill_object(&mut guest);
    assert_eq!(guest.fails(CTOR, &[object, buffer, 0, 0]), LIMIT);
    fill_object(&mut guest);
    assert_eq!(guest.call(CTOR, &[object, 0, 0, 1]), object);
    guest.memory.write_u64(object + 32, 1).unwrap();
    assert_eq!(guest.fails(DTOR, &[object]), LIMIT);
}

// PHOENIX C: inherited narrow istream regression.
#[test]
fn phoenix_c_inherited_istream_uses_caller_vbtable() {
    const IOS_DTOR: &str = "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ";
    const EXTRA: &[(&str, &str)] = &[
        (MSVCP, CTOR),
        (MSVCP, IOS_DTOR),
        (KERNEL32, "GetProcessHeap"),
        (KERNEL32, "HeapSize"),
    ];
    let mut guest = Guest::new(EXTRA, &[]);
    let object = SCRATCH;
    let table = SCRATCH + 0x300;
    let buffer = object + 0x10;
    let heap = guest.call("GetProcessHeap", &[]);
    for displacement in [0x88u64, 0xb0] {
        for offset in (0..0x200u64).step_by(8) {
            guest
                .memory
                .write_u64(object + offset, 0xA5A5_0000_0000_0000 | offset)
                .unwrap();
        }
        guest.memory.write_u64(table, displacement << 32).unwrap();
        guest.memory.write_u64(object, table).unwrap();
        let ios = object + displacement;
        let original_buffer = guest.u64_at(buffer);
        let original_vptr = guest.u64_at(ios);
        let old_slot = guest.u64_at(object + 0x60);
        assert_eq!(guest.call(CTOR, &[object, buffer, 0, 0]), object);
        assert_eq!(guest.u64_at(object), table);
        assert_eq!(guest.u64_at(object + 8), 0);
        assert_eq!(guest.u64_at(buffer), original_buffer);
        assert_eq!(guest.u64_at(object + 0x60), old_slot);
        assert_eq!(guest.u64_at(ios), original_vptr);
        assert_eq!(guest.u32_at(ios + 16), 0);
        assert_eq!(guest.u64_at(ios + 72), buffer);
        let locale = guest.u64_at(ios + 64);
        assert_ne!(locale, 0);
        assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
        assert_eq!(guest.call(IOS_DTOR, &[ios]), 0);
        assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    }
    // A malformed displacement must not touch gcount or the buffer.
    guest.memory.write_u64(table, 8u64 << 32).unwrap();
    guest.memory.write_u64(object + 8, 0x1234).unwrap();
    assert_eq!(guest.fails(CTOR, &[object, buffer, 0, 0]), LIMIT);
    assert_eq!(guest.u64_at(object + 8), 0x1234);
}
