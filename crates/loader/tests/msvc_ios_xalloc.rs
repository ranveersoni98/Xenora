// SPDX-License-Identifier: GPL-3.0-or-later

//! Rebuild with `fixtures/pe/msvc-ios-xalloc/build.sh
//! artifacts/msvc-ios-xalloc`. The guests are original C++ compiled for
//! Microsoft's x64 C++ ABI without vendor headers or binaries. Their
//! `ios_base` declaration carries the small documented `xalloc`, `iword` and
//! `pword` bodies exactly as the pinned public header does, so the compiler
//! itself chooses per optimization level: at -O0 the member functions are
//! imported, while at -O1 they are inlined and the guests import the `_Index`
//! data cell and the private `_Findarr` entry instead. Both shapes must
//! observe one shared sparse storage. The guests check the fresh-process
//! zero start, monotonic indices, data-cell agreement, address identity,
//! corresponding long and pointer fields, negative keys, zero-value slot
//! reuse, per-stream isolation, borrowed pointees, and release of the
//! runtime-owned nodes at destruction. Raw controls cover foreign and
//! corrupted chains, callback lists and memory faults. The service-level
//! checks assert Win64 nonvolatile-register preservation through the shared
//! harness.
//!
//! Algorithm, layout and decorated names follow the pinned public Microsoft
//! STL sources at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b:
//! <https://github.com/microsoft/STL/blob/0cabaf3c7e0a73fe3040aabce40cd8833e80392b/stl/inc/xiosbase>
//! and ios.cpp there. The per-process cell, node ownership set and local
//! execution results are Xenora facts, not claims about a Windows or Xbox
//! host.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::Arc;

use support::{Guest, SCRATCH, import_slot};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const MSVCP: &str = "msvcp140.dll";
const KERNEL32: &str = "kernel32.dll";
const CTOR: &str = "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ";
const INIT: &str = "?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z";
const DTOR: &str = "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ";
const XALLOC: &str = "?xalloc@ios_base@std@@SAHXZ";
const IWORD: &str = "?iword@ios_base@std@@QEAAAEAJH@Z";
const PWORD: &str = "?pword@ios_base@std@@QEAAAEAPEAXH@Z";
const FINDARR: &str = "?_Findarr@ios_base@std@@AEAAAEAU_Iosarray@12@H@Z";
const INDEX_DATA: &str = "?_Index@ios_base@std@@0HA";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, CTOR),
    (MSVCP, INIT),
    (MSVCP, DTOR),
    (MSVCP, XALLOC),
    (MSVCP, IWORD),
    (MSVCP, PWORD),
    (MSVCP, FINDARR),
    (MSVCP, INDEX_DATA),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
];

fn build_fixture() -> PathBuf {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/msvc-ios-xalloc/build.sh");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("msvc-ios-xalloc-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(&script)
        .arg(&directory)
        .output()
        .expect("run the native ios_base sparse storage fixture builder");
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

/// The import names of a compiled guest are ASCII strings in its import
/// table; their presence proves the compiler emitted the import shape the
/// test claims rather than handling the work itself.
fn imports(bytes: &[u8], symbol: &str) -> bool {
    bytes
        .windows(symbol.len())
        .any(|window| window == symbol.as_bytes())
}

#[test]
fn microsoft_x64_ios_base_xalloc_sparse_storage_is_bounded() {
    let directory = build_fixture();

    for name in ["ios-xalloc-NORMAL-O1.exe", "ios-xalloc-NORMAL-O0.exe"] {
        let bytes = fs::read(directory.join(name)).expect("read the compiled guest image");
        // Both import shapes bind the private _Findarr entry or the member
        // functions to the runtime; the data cell is shared either way.
        assert!(
            imports(&bytes, INDEX_DATA),
            "{name} imports the _Index cell"
        );
        if name.ends_with("O0.exe") {
            for symbol in [XALLOC, IWORD, PWORD] {
                assert!(imports(&bytes, symbol), "{name} imports {symbol}");
            }
        } else {
            assert!(imports(&bytes, FINDARR), "{name} imports _Findarr");
        }
        // A fresh process starts at zero in every execution: the same image
        // passes twice in independent registries.
        assert_eq!(
            run_image(&directory, name),
            ExitReason::ProcessExit(0),
            "{name}"
        );
        assert_eq!(
            run_image(&directory, name),
            ExitReason::ProcessExit(0),
            "{name} fresh replay"
        );
    }
    for name in [
        "ios-xalloc-UNKNOWN_ARRAY.exe",
        "ios-xalloc-CORRUPT_CYCLE.exe",
        "ios-xalloc-FOREIGN_ACCESS.exe",
        "ios-xalloc-UNKNOWN_CALLBACKS.exe",
    ] {
        assert_eq!(run_image(&directory, name), LIMIT, "{name}");
    }
    for name in [
        "ios-xalloc-FAULT_ACCESS.exe",
        "ios-xalloc-FAULT_DESTROY.exe",
    ] {
        let reason = run_image(&directory, name);
        assert!(
            matches!(reason, ExitReason::MemoryFault(_)),
            "{name}: {reason:?}"
        );
    }

    fs::remove_dir_all(&directory).expect("remove generated fixture images");
}

/// Read the `_Index` cell through the data import slot the harness bound.
fn index_cell(guest: &Guest) -> u64 {
    guest.u64_at(import_slot(IMPORTS, 7))
}

#[test]
fn ios_base_sparse_services_keep_windows_x64_register_and_memory_invariants() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let heap = guest.call("GetProcessHeap", &[]);
    let object = SCRATCH;
    let second = SCRATCH + 0x100;
    let buffer = SCRATCH + 0x200;

    // The exported cell starts at zero; xalloc post-increments it and the
    // data import observes every step.
    let cell = index_cell(&guest);
    assert_ne!(cell, 0);
    assert_eq!(guest.u32_at(cell), 0);
    assert_eq!(guest.call(XALLOC, &[]), 0);
    assert_eq!(guest.u32_at(cell), 1);
    assert_eq!(guest.call(XALLOC, &[]), 1);
    assert_eq!(guest.u32_at(cell), 2);

    // An initialized stream starts with an empty chain; the first access
    // allocates a zeroed 24-byte node and links it at the head.
    assert_eq!(guest.call(CTOR, &[object]), object);
    assert_eq!(guest.call(INIT, &[object, buffer, 0]), object);
    assert_eq!(guest.u64_at(object + 48), 0);
    let lo = guest.call(IWORD, &[object, 5]);
    let node = lo - 12;
    assert_ne!(lo, 0);
    assert_eq!(guest.u64_at(object + 48), node);
    assert_eq!(guest.u32_at(node + 8), 5, "index");
    assert_eq!(guest.u32_at(lo), 0, "long");
    assert_eq!(guest.u64_at(node + 16), 0, "pointer");
    assert_eq!(guest.u64_at(node), 0, "next");
    // Repeated access answers the identical address, the pointer field sits
    // four bytes later in the same node, and the private entry answers the
    // node itself.
    assert_eq!(guest.call(IWORD, &[object, 5]), lo);
    assert_eq!(guest.call(PWORD, &[object, 5]), lo + 4);
    assert_eq!(guest.call(FINDARR, &[object, 5]), node);

    // A zero-valued node is retitled to the next fresh index instead of
    // allocating; once written, the next fresh index allocates again. The
    // first node's long is nonzero here so it is never a recycling
    // candidate.
    guest.memory.write_u32(lo, 42).unwrap();
    let zeroed = guest.call(IWORD, &[object, 6]);
    assert_ne!(zeroed, lo);
    assert_eq!(guest.call(IWORD, &[object, 7]), zeroed);
    assert_eq!(guest.u32_at(zeroed - 12 + 8), 7, "retitled index");
    assert_eq!(guest.call(IWORD, &[object, 6]), zeroed);
    guest.memory.write_u32(zeroed, 1).unwrap();
    let grown = guest.call(IWORD, &[object, 8]);
    assert_ne!(grown, zeroed);
    assert_ne!(grown, lo);
    assert_eq!(guest.u32_at(grown), 0, "fresh nodes are zeroed");
    guest.memory.write_u32(grown, 1).unwrap();

    // A negative key is an ordinary signed index.
    let negative = guest.call(IWORD, &[object, -7i32 as u32 as u64]);
    assert_ne!(negative, 0);
    assert_eq!(guest.u32_at(negative), 0);

    // Per-stream isolation: a second stream allocates its own node for the
    // same index.
    assert_eq!(guest.call(CTOR, &[second]), second);
    assert_eq!(guest.call(INIT, &[second, buffer, 0]), second);
    let other = guest.call(IWORD, &[second, 5]);
    assert_ne!(other, lo);
    assert_eq!(guest.u32_at(other), 0);

    // Destruction releases the runtime-owned nodes and clears the head word.
    let nodes = [node, zeroed - 12, grown - 12, negative - 12];
    for node in nodes {
        assert_ne!(guest.call("HeapSize", &[heap, 0, node]), u64::MAX);
    }
    assert_eq!(guest.call(DTOR, &[object]), 0);
    assert_eq!(guest.u64_at(object + 48), 0, "cleared head");
    for node in nodes {
        assert_eq!(guest.call("HeapSize", &[heap, 0, node]), u64::MAX);
    }
    assert_eq!(guest.call(DTOR, &[second]), 0);
    assert_eq!(guest.call("HeapSize", &[heap, 0, other - 12]), u64::MAX);

    // A foreign record in the chain refuses at access and at destruction
    // before any mutation; the runtime-owned node survives both refusals.
    assert_eq!(guest.call(CTOR, &[object]), object);
    assert_eq!(guest.call(INIT, &[object, buffer, 0]), object);
    let owned = guest.call(IWORD, &[object, 5]) - 12;
    guest.memory.write_u64(object + 48, object).unwrap();
    assert_eq!(guest.fails(IWORD, &[object, 9]), LIMIT);
    assert_eq!(guest.fails(DTOR, &[object]), LIMIT);
    assert_ne!(guest.call("HeapSize", &[heap, 0, owned]), u64::MAX);

    // A corrupted cycle of runtime-owned nodes refuses as well.
    guest.memory.write_u64(object + 48, owned).unwrap();
    guest.memory.write_u64(owned, owned).unwrap();
    assert_eq!(guest.fails(DTOR, &[object]), LIMIT);
    guest.memory.write_u64(owned, 0).unwrap();

    // A callback list refuses before the array chain is touched.
    guest.memory.write_u64(object + 56, object).unwrap();
    assert_eq!(guest.fails(DTOR, &[object]), LIMIT);
    assert_ne!(guest.call("HeapSize", &[heap, 0, owned]), u64::MAX);
    guest.memory.write_u64(object + 56, 0).unwrap();
    assert_eq!(guest.call(DTOR, &[object]), 0);
    assert_eq!(guest.call("HeapSize", &[heap, 0, owned]), u64::MAX);

    // Invalid objects fault rather than touching unmapped memory.
    assert!(matches!(
        guest.fails(IWORD, &[u64::MAX, 3]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(PWORD, &[u64::MAX, 3]),
        ExitReason::MemoryFault(_)
    ));
    assert!(matches!(
        guest.fails(FINDARR, &[u64::MAX, 3]),
        ExitReason::MemoryFault(_)
    ));

    // A second independent registry restarts the index source at zero.
    let fresh = Guest::new(IMPORTS, &[]);
    assert_eq!(fresh.u32_at(index_cell(&fresh)), 0);
}
