// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guest exercises the Microsoft classic locale lifetime end to end,
//! and raw service controls cover the object layout, the reference protocol,
//! the storage handoff and the explicit refusals.
use std::sync::Arc;

mod support;

use support::Guest;
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};

const MSVCP: &str = "msvcp140.dll";
const VTABLES: &str = "xenora_msvcp140_vtables.dll";
const KERNEL32: &str = "kernel32.dll";
const INIT: &str = "?_Init@locale@std@@SAPEAV_Locimp@12@_N@Z";
const GETGLOBAL: &str = "?_Getgloballocale@locale@std@@SAPEAV_Locimp@12@XZ";
const SETGLOBAL: &str = "?_Setgloballocale@locale@std@@CAXPEAX@Z";
const CLASSIC: &str = "?classic@locale@std@@SAAEBV12@XZ";
const NEW_TRANSPARENT: &str = "?_New_Locimp@_Locimp@locale@std@@SAPEAV123@_N@Z";
const NEW_COPY: &str = "?_New_Locimp@_Locimp@locale@std@@SAPEAV123@AEBV123@@Z";
const LOCIMP_DTOR: &str = "?_Locimp_dtor@_Locimp@locale@std@@SAXPEAV123@@Z";
const DELETING_DTOR: &str = "??_G_Locimp@locale@std@@UEAAPEAXI@Z";
const INCREF_SLOT: &str = "?_Incref@facet@locale@std@@UEAAXXZ";
const DECREF_SLOT: &str = "?_Decref@facet@locale@std@@UEAAPEAV_Facet_base@3@XZ";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);

const IMPORTS: &[(&str, &str)] = &[
    (MSVCP, INIT),
    (MSVCP, GETGLOBAL),
    (MSVCP, SETGLOBAL),
    (MSVCP, CLASSIC),
    (MSVCP, NEW_TRANSPARENT),
    (MSVCP, NEW_COPY),
    (MSVCP, LOCIMP_DTOR),
    (VTABLES, DELETING_DTOR),
    (VTABLES, INCREF_SLOT),
    (VTABLES, DECREF_SLOT),
    (KERNEL32, "GetProcessHeap"),
    (KERNEL32, "HeapSize"),
];

#[test]
fn classic_locale_lifetime_identity_and_references() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let result = run_synthetic_startup(
        include_bytes!("../../../fixtures/pe/msvc-locale-lifetime.exe"),
        StartupLayout {
            image_base: 0x1_4000_0000,
            stack_top: 0x2_0001_0000,
            tls_base: 0x3_0000_0000,
        },
        registry,
        2_000_000,
    )
    .unwrap();
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
}

#[test]
fn classic_locale_services_keep_the_documented_layout_and_refusals() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let heap = guest.call("GetProcessHeap", &[]);

    // `_Init` creates the shared pair lazily: the implementation answers the
    // "C" mask and name, with two baseline references plus the caller's.
    let imp = guest.call(INIT, &[1]);
    assert_ne!(imp, 0);
    assert_eq!(guest.u32_at(imp + 8), 3);
    assert_eq!(guest.u32_at(imp + 32), 63, "category::all");
    let name = guest.u64_at(imp + 40);
    assert_eq!(guest.memory.read_u8(name).unwrap(), b'C');
    // The empty vector and the opaque transparency flag of a global locale.
    assert_eq!(guest.u64_at(imp + 16), 0);
    assert_eq!(guest.u64_at(imp + 24), 0);
    assert_eq!(guest.memory.read_u8(imp + 36).unwrap(), 0);

    // Without the incref flag the count does not move; the object is shared.
    assert_eq!(guest.call(INIT, &[0]), imp);
    assert_eq!(guest.u32_at(imp + 8), 3);
    assert_eq!(guest.call(INIT, &[1]), imp);
    assert_eq!(guest.u32_at(imp + 8), 4);

    // The classic wrapper is one immutable object holding the implementation.
    let wrapper = guest.call(CLASSIC, &[]);
    assert_ne!(wrapper, 0);
    assert_eq!(guest.call(CLASSIC, &[]), wrapper);
    assert_eq!(guest.u64_at(wrapper), imp);

    // The raw global cell round-trips through its accessors.
    assert_eq!(guest.call(GETGLOBAL, &[]), imp);
    guest.call(SETGLOBAL, &[imp]);
    assert_eq!(guest.call(GETGLOBAL, &[]), imp);

    // A fresh transparent implementation: reference count one, empty vector,
    // the transparency flag and the "*" name.
    let t = guest.call(NEW_TRANSPARENT, &[1]);
    assert_ne!(t, 0);
    assert_eq!(guest.u32_at(t + 8), 1);
    assert_eq!(guest.u64_at(t + 16), 0);
    assert_eq!(guest.u64_at(t + 24), 0);
    assert_eq!(guest.memory.read_u8(t + 36).unwrap(), 1);
    let star = guest.u64_at(t + 40);
    assert_eq!(guest.memory.read_u8(star).unwrap(), b'*');
    // The virtual table is shared: slot order is deleting destructor, incref,
    // decref, and the type-information word before slot 0 is zero.
    let vftable = guest.u64_at(t);
    assert_eq!(guest.u64_at(vftable - 8), 0, "no type information");
    assert_eq!(guest.u64_at(imp), vftable, "shared table");

    // The reference slots dispatch the base accounting.
    guest.call(INCREF_SLOT, &[t]);
    assert_eq!(guest.u32_at(t + 8), 2);
    assert_eq!(guest.call(DECREF_SLOT, &[t]), 0);
    assert_eq!(guest.u32_at(t + 8), 1);

    // Copying the non-classic implementation produces a distinct twin sharing
    // the immutable name literal.
    let twin = guest.call(NEW_COPY, &[t]);
    assert_ne!(twin, 0);
    assert_ne!(twin, t);
    assert_eq!(guest.u32_at(twin + 8), 1);
    assert_eq!(guest.memory.read_u8(twin + 36).unwrap(), 1);
    assert_eq!(guest.u64_at(twin + 40), star);

    // Copying the classic implementation is the facet-construction path: an
    // explicit refusal, before any mutation.
    assert_eq!(guest.fails(NEW_COPY, &[imp]), LIMIT);

    // The deleting destructor: flag 0 destroys in place, flag 1 also frees
    // the storage, and unknown flags stop the guest before any mutation.
    assert_ne!(guest.call("HeapSize", &[heap, 0, twin]), u64::MAX);
    assert_eq!(guest.call(DELETING_DTOR, &[twin, 1]), twin);
    assert_eq!(guest.call("HeapSize", &[heap, 0, twin]), u64::MAX);
    for flags in [2, 3] {
        assert_eq!(guest.fails(DELETING_DTOR, &[t, flags]), LIMIT);
    }
    assert_eq!(guest.u32_at(t + 8), 1, "no mutation on refusal");
    assert_eq!(guest.call(DELETING_DTOR, &[t, 1]), t);

    // `_Locimp_dtor` on an empty vector releases nothing and answers zero.
    let plain = guest.call(NEW_TRANSPARENT, &[0]);
    assert_eq!(guest.call(LOCIMP_DTOR, &[plain]), 0);
    assert_eq!(guest.call(DELETING_DTOR, &[plain, 1]), plain);

    // Invalid objects fault rather than mutating unmapped memory.
    assert!(matches!(
        guest.fails(LOCIMP_DTOR, &[u64::MAX]),
        ExitReason::MemoryFault(_)
    ));
}
