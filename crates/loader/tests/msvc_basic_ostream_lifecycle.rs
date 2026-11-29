// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-basic-ostream-lifecycle/build.sh
//! artifacts/msvc-basic-ostream-lifecycle`. The guests are original C++
//! compiled for Microsoft's x64 C++ ABI without vendor headers or binaries.
//! Their stream classes declare members without bodies, so the compiler itself
//! emits the hidden most-derived constructor flag, the virtual-base destructor
//! (imported at -O0, emitted locally at -O1), virtual deletion and the derived
//! class's own construction of the virtual base. The guests check every
//! initialized word, the shared vbtable data import, write and flush through
//! the stream-buffer services, automatic, heap, placement and derived objects,
//! storage reuse, locale and storage release, and a producer/consumer DLL
//! handoff. Raw controls cover memory faults and explicit refusals. The
//! service-level checks assert Win64 nonvolatile-register preservation through
//! the shared harness.
//!
//! Class shape and member semantics follow the pinned public Microsoft STL
//! sources at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b:
//! <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/__msvc_ostream.hpp>.
//! The calling convention is the one clang's `x86_64-pc-windows-msvc` target
//! emits. The synthesized tables, shared classic-locale objects and local execution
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
const VTABLES: &str = "xenora_msvcp140_vtables.dll";
const KERNEL32: &str = "kernel32.dll";
const CTOR: &str = "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z";
const DTOR: &str = "??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const VBASE_DTOR: &str = "??_D?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ";
const DELETING_DTOR: &str = "??_G?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAAPEAXI@Z";
const CLASSIC: &str = "?classic@locale@std@@SAAEBV12@XZ";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
const POISON: u64 = 0xA5A5_0000_0000;

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, CTOR),
    (MSVCP, DTOR),
    (MSVCP, VBASE_DTOR),
    (VTABLES, DELETING_DTOR),
    (MSVCP, CLASSIC),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
    (KERNEL32, "HeapAlloc"),
];

fn build_fixture() -> PathBuf {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/pe/msvc-basic-ostream-lifecycle/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "msvc-basic-ostream-lifecycle-{}",
        std::process::id()
    ));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native basic_ostream fixture builder");
    assert!(
        build.status.success(),
        "{} failed:\n{}{}",
        script.display(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    directory
}

fn run_image(directory: &Path, name: &str) -> ExitReason {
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
    result.execution.exit_reason
}

fn run_package(directory: &Path) {
    let read = |name| fs::read(directory.join(name)).expect("read the compiled package image");
    let images = [
        read("basic-ostream-lifecycle-package.exe"),
        read("xenora_ostream_consumer.dll"),
        read("xenora_ostream_producer.dll"),
    ];
    let package = [
        PackageModule {
            file_name: "basic-ostream-lifecycle-package.exe",
            bytes: &images[0],
        },
        PackageModule {
            file_name: "xenora_ostream_consumer.dll",
            bytes: &images[1],
        },
        PackageModule {
            file_name: "xenora_ostream_producer.dll",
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
    let result = run_package_startup(&package, layout, 0, registry, 200_000, None)
        .expect("the explicit package starts");
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(services.exit_status(), Some(0));
    assert_eq!(result.diagnostics.unresolved_imports().count(), 0);
}

#[test]
fn microsoft_x64_basic_ostream_lifecycle_is_bounded() {
    let directory = build_fixture();

    for name in [
        "basic-ostream-lifecycle-NORMAL-O1.exe",
        "basic-ostream-lifecycle-NORMAL-O0.exe",
    ] {
        assert_eq!(
            run_image(&directory, name),
            ExitReason::ProcessExit(0),
            "{name}"
        );
    }
    for name in [
        "basic-ostream-lifecycle-FAULT_CONSTRUCT.exe",
        "basic-ostream-lifecycle-FAULT_DERIVED.exe",
        "basic-ostream-lifecycle-FAULT_DESTROY.exe",
    ] {
        let reason = run_image(&directory, name);
        assert!(
            matches!(reason, ExitReason::MemoryFault(_)),
            "{name}: {reason:?}"
        );
    }
    for name in [
        "basic-ostream-lifecycle-UNSUPPORTED_STANDARD.exe",
        "basic-ostream-lifecycle-UNSUPPORTED_TIDY.exe",
        "basic-ostream-lifecycle-UNSUPPORTED_ARRAY_DELETE.exe",
    ] {
        assert_eq!(run_image(&directory, name), LIMIT, "{name}");
    }
    run_package(&directory);

    fs::remove_dir_all(&directory).expect("remove generated fixture images");
}

fn poison(guest: &mut Guest, object: u64, words: u64) {
    for index in 0..words {
        guest
            .memory
            .write_u64(object + index * 8, POISON + index)
            .unwrap();
    }
}

/// Check the `basic_ios` member data that `init` writes at `ios`.
fn assert_initialized(guest: &Guest, ios: u64, buffer: u64, state: u32) -> u64 {
    assert_eq!(guest.u64_at(ios + 8), 0, "standard slot");
    assert_eq!(guest.u32_at(ios + 16), state, "state");
    assert_eq!(guest.u32_at(ios + 20), 0, "exceptions");
    assert_eq!(guest.u32_at(ios + 24), 0x0201, "flags");
    assert_eq!(guest.u32_at(ios + 28), 0, "reserved flags");
    assert_eq!(guest.u64_at(ios + 32), 6, "precision");
    assert_eq!(guest.u64_at(ios + 40), 0, "width");
    assert_eq!(guest.u64_at(ios + 48), 0, "array");
    assert_eq!(guest.u64_at(ios + 56), 0, "callbacks");
    let locale = guest.u64_at(ios + 64);
    assert_ne!(locale, 0, "locale");
    assert_eq!(guest.u64_at(ios + 72), buffer, "stream buffer");
    assert_eq!(guest.u64_at(ios + 80), 0, "tie");
    assert_eq!(guest.u64_at(ios + 88), 0x20, "fill");
    locale
}

#[test]
fn basic_ostream_services_keep_windows_x64_register_and_memory_invariants() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let heap = guest.call("GetProcessHeap", &[]);
    let object = SCRATCH;
    let buffer = SCRATCH + 0x400;

    // Most derived: every word of the 112-byte object except the four
    // alignment bytes before vtordisp is written. The vbtable is {0, 16}, the
    // complete-object vtordisp is zero, and slot 0 is the deleting destructor.
    poison(&mut guest, object, 15);
    assert_eq!(guest.call(CTOR, &[object, buffer, 0, 1]), object);
    let vbtable = guest.u64_at(object);
    assert_eq!(guest.u32_at(vbtable), 0);
    assert_eq!(guest.u32_at(vbtable + 4), 16);
    assert_eq!(guest.u32_at(object + 8), (POISON + 1) as u32, "alignment");
    assert_eq!(guest.u32_at(object + 12), 0, "vtordisp");
    let vftable = guest.u64_at(object + 16);
    let slot = guest.u64_at(vftable);
    assert_ne!(slot, 0);
    assert_eq!(guest.u64_at(vftable - 8), 0, "no type information");
    let locale = assert_initialized(&guest, object + 16, buffer, 0);
    let implementation = guest.u64_at(locale);
    assert_ne!(implementation, 0, "classic locale implementation");
    let classic = guest.call(CLASSIC, &[]);
    assert_eq!(
        guest.u64_at(classic),
        implementation,
        "shared classic locale"
    );
    assert_eq!(
        guest.u32_at(implementation + 8),
        3,
        "stream owns one reference"
    );
    assert_eq!(guest.u64_at(object + 112), POISON + 14, "past the object");
    assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    assert_eq!(guest.call(VBASE_DTOR, &[object]), 0);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    assert_eq!(
        guest.u32_at(implementation + 8),
        2,
        "baseline references remain"
    );

    // The tables are shared, the null buffer sets badbit, and only the low
    // byte of the bool and the low 32 bits of the hidden flag are read.
    poison(&mut guest, object, 15);
    assert_eq!(
        guest.call(CTOR, &[object, 0, 0xFF00, 0xFFFF_FFFF_0000_0001]),
        object
    );
    assert_eq!(guest.u64_at(object), vbtable);
    assert_eq!(guest.u64_at(object + 16), vftable);
    assert_initialized(&guest, object + 16, 0, 4);
    assert_eq!(guest.call(VBASE_DTOR, &[object]), 0);

    // Not most derived: a derived class's own vbtable places the base at 24.
    // Its vbtable pointer stays, its data member and alignment padding are
    // untouched, and the base constructor leaves the intermediate vtordisp
    // displacement 24 - 16. The base's virtual-table word is this class's
    // table until the derived constructor replaces it. The low 32 bits of the
    // hidden flag are zero here.
    let derived_vbtable = SCRATCH + 0x300;
    guest.memory.write_u32(derived_vbtable, 0).unwrap();
    guest.memory.write_u32(derived_vbtable + 4, 24).unwrap();
    poison(&mut guest, object, 16);
    guest.memory.write_u64(object, derived_vbtable).unwrap();
    assert_eq!(
        guest.call(CTOR, &[object, buffer, 0, 0xFFFF_FFFF_0000_0000]),
        object
    );
    assert_eq!(guest.u64_at(object), derived_vbtable);
    assert_eq!(guest.u64_at(object + 8), POISON + 1);
    assert_eq!(guest.u32_at(object + 16), (POISON + 2) as u32, "alignment");
    assert_eq!(guest.u32_at(object + 20), 8, "intermediate vtordisp");
    assert_eq!(guest.u64_at(object + 24), vftable);
    let locale = assert_initialized(&guest, object + 24, buffer, 0);
    // `~basic_ostream` receives the base and only restores its table word.
    guest.memory.write_u64(object + 24, POISON).unwrap();
    assert_eq!(guest.call(DTOR, &[object + 24]), 0);
    assert_eq!(guest.u64_at(object + 24), vftable);
    assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);

    // The virtual-table slot is the deleting destructor: flag 0 destroys in
    // place and returns the complete object; flag 1 also frees CRT storage.
    poison(&mut guest, object, 15);
    assert_eq!(guest.call(CTOR, &[object, buffer, 0, 1]), object);
    let locale = guest.u64_at(object + 16 + 64);
    assert_eq!(guest.call(DELETING_DTOR, &[object + 16, 0]), object);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    let storage = guest.call("HeapAlloc", &[heap, 0, 112]);
    assert_ne!(storage, 0);
    assert_eq!(guest.call(CTOR, &[storage, buffer, 0, 1]), storage);
    let locale = guest.u64_at(storage + 16 + 64);
    assert_eq!(guest.call(DELETING_DTOR, &[storage + 16, 1]), storage);
    assert_eq!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
    assert_eq!(guest.call("HeapSize", &[heap, 0, storage]), u64::MAX);

    // Invalid objects fault rather than mutating an unmapped address, and a
    // derived vbtable that is not mapped faults before any write.
    assert!(matches!(
        guest.fails(CTOR, &[u64::MAX, 0, 0, 1]),
        ExitReason::MemoryFault(_)
    ));
    poison(&mut guest, object, 15);
    guest.memory.write_u64(object, 0x7FF0_0000_0000).unwrap();
    assert!(matches!(
        guest.fails(CTOR, &[object, buffer, 0, 0]),
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(guest.u64_at(object + 8), POISON + 1);
    assert!(matches!(
        guest.fails(VBASE_DTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(DTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));

    // Standard-stream registration, array deletion and owned cleanup state
    // stay explicit refusals, before any mutation.
    poison(&mut guest, object, 15);
    assert_eq!(guest.fails(CTOR, &[object, 0, 1, 1]), LIMIT);
    for index in 0..15 {
        assert_eq!(guest.u64_at(object + index * 8), POISON + index);
    }
    assert_eq!(guest.call(CTOR, &[object, 0, 0, 1]), object);
    let locale = guest.u64_at(object + 16 + 64);
    for flags in [2, 3, 4] {
        assert_eq!(guest.fails(DELETING_DTOR, &[object + 16, flags]), LIMIT);
    }
    guest.memory.write_u64(object + 16 + 56, 1).unwrap();
    assert_eq!(guest.fails(VBASE_DTOR, &[object]), LIMIT);
    assert_ne!(guest.call("HeapSize", &[heap, 0, locale]), u64::MAX);
}
