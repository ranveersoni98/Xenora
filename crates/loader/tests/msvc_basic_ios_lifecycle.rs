// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-basic-ios-lifecycle/build.sh
//! artifacts/msvc-basic-ios-lifecycle`. Each translation unit is compiled
//! independently for Microsoft's x64 C++ ABI without vendor headers or
//! binaries. The original guests check construction, both stream-buffer
//! forms, state queries, destruction, storage reuse, explicit refusals and a
//! producer/consumer DLL handoff. The service-level checks additionally assert
//! Win64 nonvolatile-register preservation through the shared harness.
//!
//! Field offsets and semantics follow the pinned public Microsoft STL sources
//! at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b:
//! <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/ios>
//! and <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase>.
//! The shared classic-locale objects, heap bookkeeping and local execution
//! results are Xenora facts, not claims about a Windows or Xbox host.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use support::{Guest, SCRATCH};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::module_graph::PackageModule;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{PackageStartupLayout, run_package_startup};

const MSVCP: &str = "msvcp140.dll";
const KERNEL32: &str = "kernel32.dll";
const CTOR: &str = "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ";
const DTOR: &str = "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const INIT: &str = "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z";
const BASE_CTOR: &str = "??0ios_base@std@@IEAA@XZ";
const BASE_DTOR: &str = "??1ios_base@std@@UEAA@XZ";
const RDSTATE: &str = "?rdstate@ios_base@std@@QEBAHXZ";
const GOOD: &str = "?good@ios_base@std@@QEBA_NXZ";
const BAD: &str = "?bad@ios_base@std@@QEBA_NXZ";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, CTOR),
    (MSVCP, DTOR),
    (MSVCP, INIT),
    (MSVCP, BASE_CTOR),
    (MSVCP, BASE_DTOR),
    (MSVCP, RDSTATE),
    (MSVCP, GOOD),
    (MSVCP, BAD),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
];

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-basic-ios-lifecycle/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-basic-ios-lifecycle-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native basic_ios fixture builder");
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

fn run_package(directory: &Path) {
    let read = |name| fs::read(directory.join(name)).expect("read the compiled package image");
    let images = [
        read("basic-ios-lifecycle-package.exe"),
        read("xenora_ios_consumer.dll"),
        read("xenora_ios_producer.dll"),
    ];
    let package = [
        PackageModule {
            file_name: "basic-ios-lifecycle-package.exe",
            bytes: &images[0],
        },
        PackageModule {
            file_name: "xenora_ios_consumer.dll",
            bytes: &images[1],
        },
        PackageModule {
            file_name: "xenora_ios_producer.dll",
            bytes: &images[2],
        },
    ];
    let layout = PackageStartupLayout {
        arena: ModuleLayoutArena {
            base: 0x1_0000_0000,
            size: 0x1000_0000,
        },
        stack_top: 0x2_0001_0000,
        thread_tls_base: 0x3_0000_0000,
    };
    let services = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&services));
    let result = run_package_startup(&package, layout, 0, registry, 20_000, None)
        .expect("the explicit package starts");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(70));
    assert_eq!(services.exit_status(), Some(70));
    assert_eq!(result.diagnostics.unresolved_imports().count(), 0);
}

fn fill_object(guest: &mut Guest, object: u64) {
    for offset in (0..96).step_by(8) {
        guest
            .memory
            .write_u64(object + offset, 0xA5A5_0000 + offset)
            .unwrap();
    }
}

#[test]
fn microsoft_x64_basic_ios_lifecycle_is_bounded() {
    let directory = build_fixture();

    // Original compiler-built guests: supported lifecycle, base lifecycle and
    // deterministic memory/refusal controls.
    run_image(
        &directory,
        "basic-ios-lifecycle-NORMAL.exe",
        ExitReason::ProcessExit(0),
    );
    run_image(
        &directory,
        "basic-ios-lifecycle-BASE.exe",
        ExitReason::ProcessExit(0),
    );
    for name in [
        "basic-ios-lifecycle-FAULT_CONSTRUCT.exe",
        "basic-ios-lifecycle-FAULT_INIT.exe",
        "basic-ios-lifecycle-FAULT_DESTROY.exe",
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
        .expect("the fault guest starts");
        assert!(
            matches!(result.execution.exit_reason, ExitReason::MemoryFault(_)),
            "{name}"
        );
    }
    run_image(
        &directory,
        "basic-ios-lifecycle-UNSUPPORTED_STANDARD.exe",
        LIMIT,
    );
    run_image(
        &directory,
        "basic-ios-lifecycle-UNSUPPORTED_TIDY.exe",
        LIMIT,
    );
    run_package(&directory);

    fs::remove_dir_all(&directory).expect("remove generated fixture images");
}

#[test]
fn basic_ios_services_keep_windows_x64_register_and_memory_invariants() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let object = SCRATCH;
    let buffer = SCRATCH + 0x200;

    // The protected constructor clears every field after the guest-owned vptr
    // and returns `this`; the harness checks all eight nonvolatile registers.
    fill_object(&mut guest, object);
    assert_eq!(guest.call(CTOR, &[object]), object);
    assert_eq!(guest.u64_at(object), 0xA5A5_0000);
    for offset in [8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88] {
        assert_eq!(guest.u64_at(object + offset), 0, "offset {offset}");
    }

    // A guest-owned buffer initializes the documented nonstandard fields.
    assert_eq!(guest.call(INIT, &[object, buffer, 0]), object);
    assert_eq!(guest.u32_at(object + 16), 0);
    assert_eq!(guest.u32_at(object + 20), 0);
    assert_eq!(guest.u32_at(object + 24), 0x0201);
    assert_eq!(guest.u32_at(object + 28), 0);
    assert_eq!(guest.u64_at(object + 32), 6);
    assert_eq!(guest.u64_at(object + 40), 0);
    assert_eq!(guest.u64_at(object + 48), 0);
    assert_eq!(guest.u64_at(object + 56), 0);
    let locale = guest.u64_at(object + 64);
    assert_ne!(locale, 0);
    assert_eq!(guest.u64_at(object + 72), buffer);
    assert_eq!(guest.u64_at(object + 80), 0);
    assert_eq!(guest.u64_at(object + 88), 0x20);
    assert_eq!(guest.call(RDSTATE, &[object]), 0);
    assert_eq!(guest.call(GOOD, &[object]), 1);
    assert_eq!(guest.call(BAD, &[object]), 0);
    assert_eq!(guest.call(DTOR, &[object]), 0);
    let heap = guest.call("GetProcessHeap", &[]);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);

    // A null buffer sets badbit without touching the vptr or buffer field.
    fill_object(&mut guest, object);
    assert_eq!(guest.call(CTOR, &[object]), object);
    assert_eq!(guest.call(INIT, &[object, 0, 0]), object);
    assert_eq!(guest.u32_at(object + 16), 4);
    assert_eq!(guest.u64_at(object + 72), 0);
    assert_eq!(guest.call(RDSTATE, &[object]), 4);
    assert_eq!(guest.call(GOOD, &[object]), 0);
    assert_eq!(guest.call(BAD, &[object]), 1);
    assert_eq!(guest.call(DTOR, &[object]), 0);

    // Direct base construction clears only the documented `ios_base` span.
    fill_object(&mut guest, object);
    assert_eq!(guest.call(BASE_CTOR, &[object]), object);
    assert_eq!(guest.u64_at(object), 0xA5A5_0000);
    for offset in [8, 16, 24, 32, 40, 48, 56, 64] {
        assert_eq!(guest.u64_at(object + offset), 0, "base offset {offset}");
    }
    for offset in [72, 80, 88] {
        assert_ne!(guest.u64_at(object + offset), 0, "derived offset {offset}");
    }
    assert_eq!(guest.call(BASE_DTOR, &[object]), 0);

    // Invalid object pointers fault; unsupported state stops with the runtime
    // limit instead of being silently accepted.
    assert!(matches!(
        guest.fails(CTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(INIT, &[u64::MAX, 0, 0]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(DTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(guest.call(CTOR, &[object]), object);
    assert_eq!(guest.fails(INIT, &[object, buffer, 1]), LIMIT);
    assert_eq!(guest.call(INIT, &[object, buffer, 0]), object);
    guest.memory.write_u64(object + 56, object).unwrap();
    assert_eq!(guest.fails(DTOR, &[object]), LIMIT);
}
