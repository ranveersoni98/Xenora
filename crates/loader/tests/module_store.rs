// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded provisioned module store and transactional runtime load preparation.
//!
//! These cases use original multi-DLL and codecvt fixtures and exercise load
//! preparation without executing guest code.

use std::collections::BTreeSet;
use std::sync::Arc;

use xenora_loader::export_table::ExportTableError;
use xenora_loader::import_table::{ImportName, ImportTableError};
use xenora_loader::imports::ServiceStatus;
use xenora_loader::module_graph::{ModuleGraph, PackageModule};
use xenora_loader::module_layout::{AddressInterval, ModuleLayoutArena};
use xenora_loader::module_tls::ModuleTlsError;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{
    GuestMemory, ImportDisposition, ImportFailure, ImportRegistry, MemoryError, MemoryPermissions,
    ModuleStoreError, PreparedModuleLoad, ProvisionedModuleStore, RuntimeLoadPreparationError,
    prepare_runtime_load,
};

const CODECVT: &[u8] = include_bytes!("../../../fixtures/pe/msvc-codecvt-ids.exe");
const CONSUMER: &[u8] = include_bytes!("../../../fixtures/pe/multidll/multidll-consumer.exe");
const CHAIN: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll");
const MATH: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");

const ARENA_BASE: u64 = 0x1_0000_0000;
const ARENA_SIZE: u64 = 0x1000_0000;
const TLS_BASE: u64 = 0x3_0000_0000;
const TLS_SIZE: u64 = 0x1000;

fn registry() -> ImportRegistry {
    let services = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut imports = ImportRegistry::new();
    register_standard_services(&mut imports, services);
    imports
}

fn arena() -> ModuleLayoutArena {
    ModuleLayoutArena {
        base: ARENA_BASE,
        size: ARENA_SIZE,
    }
}

fn occupied() -> Vec<AddressInterval> {
    vec![AddressInterval::new(TLS_BASE, TLS_BASE + TLS_SIZE)]
}

fn store_of(modules: &[(&str, &[u8])]) -> ProvisionedModuleStore {
    let services = registry();
    let mut store = ProvisionedModuleStore::new();
    for (name, bytes) in modules {
        store
            .insert(*name, *bytes, &services)
            .unwrap_or_else(|error| panic!("admit {name}: {error}"));
    }
    store
}

#[test]
fn single_dll_prepares_without_executing_guest_code() {
    let store = store_of(&[("xenora_math.dll", MATH)]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let prepared = prepare_runtime_load(
        &store,
        &["xenora_math.dll"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("the single DLL prepares");

    assert_eq!(prepared.roots, ["xenora_math.dll"]);
    assert_eq!(prepared.reservations.len(), 1);
    assert_eq!(prepared.graph.modules().len(), 1);
    assert_eq!(prepared.service_bindings, 0);
    assert_eq!(prepared.diagnostics.unresolved_imports().count(), 0);
    assert!(prepared.diagnostics.modules[0].tls_index.is_some());
    assert!(prepared.tls.iter().any(|report| {
        report
            .prepared
            .as_ref()
            .is_some_and(|prepared| !prepared.callbacks.is_empty())
    }));
}

#[test]
fn dependency_chain_binds_package_and_service_slots_for_readback() {
    let store = store_of(&[
        ("xenora_math.dll", MATH),
        ("multidll-consumer.exe", CONSUMER),
        ("xenora_chain.dll", CHAIN),
    ]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let prepared = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("the transitive chain prepares");

    assert_eq!(prepared.reservations.len(), 3);
    assert_eq!(prepared.diagnostics.unresolved_imports().count(), 0);
    assert_eq!(prepared.service_bindings, 1);

    let package_import = prepared
        .diagnostics
        .imports
        .iter()
        .find(|import| {
            import.requested_module == "xenora_math.dll" && import.symbol.to_string() == "XenoraAdd"
        })
        .expect("the data and function imports from the leaf");
    let ImportDisposition::Package { target_address, .. } = package_import.disposition else {
        panic!(
            "the leaf export must bind from the package: {:?}",
            package_import
        );
    };
    let base = prepared.reservations[package_import.image_index].base;
    assert_eq!(
        memory
            .read_u64(base + u64::from(package_import.iat_rva))
            .expect("the package IAT slot is mapped"),
        target_address
    );

    let service_import = prepared
        .diagnostics
        .imports
        .iter()
        .find(|import| import.requested_module == "kernel32.dll")
        .expect("the ExitProcess service import");
    let ImportDisposition::Service { address, .. } = service_import.disposition else {
        panic!("the service must win for its own key: {:?}", service_import);
    };
    let base = prepared.reservations[service_import.image_index].base;
    assert_eq!(
        memory
            .read_u64(base + u64::from(service_import.iat_rva))
            .expect("the service IAT slot is mapped"),
        address
    );
}

#[test]
fn package_export_wins_over_same_key_service_for_runtime_image() {
    // A host service registered under the same module+symbol key as a
    // package export must not shadow it: package exports bind first, and
    // services only fill slots the graph could not resolve. The real image
    // is admitted as an identity-checked runtime image (the explicit-load
    // exception to the service-name collision rule), mirroring a
    // title-provided DLL such as Bink2Scarlett.dll loaded at runtime.
    let admitting = registry();
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_runtime_image("xenora_math.dll".to_owned(), MATH.to_vec(), &admitting)
        .expect("identity-checked runtime image admission");
    store
        .insert("multidll-consumer.exe", CONSUMER, &admitting)
        .expect("ordinary consumer admission");
    store
        .insert("xenora_chain.dll", CHAIN, &admitting)
        .expect("ordinary chain admission");

    let mut services = registry();
    services
        .try_register(
            "xenora_math.dll",
            ImportName::Name("XenoraAdd".to_owned()),
            ServiceStatus::Implemented,
            Arc::new(|_, _, _| Ok(0xdead)),
        )
        .unwrap();

    let mut memory = GuestMemory::new();
    let prepared = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("the runtime-image package prepares despite the same-key service");

    let package_import = prepared
        .diagnostics
        .imports
        .iter()
        .find(|import| {
            import.requested_module == "xenora_math.dll" && import.symbol.to_string() == "XenoraAdd"
        })
        .expect("the leaf import");
    let ImportDisposition::Package { target_address, .. } = package_import.disposition else {
        panic!(
            "the package export must win over the same-key service: {:?}",
            package_import.disposition
        );
    };
    let math = prepared
        .reservations
        .iter()
        .find(|reservation| {
            prepared.graph.modules()[reservation.image_index].canonical_file_name
                == "xenora_math.dll"
        })
        .expect("the math reservation");
    assert!(
        (math.base..math.end).contains(&target_address),
        "target {target_address:#x} must land inside the package image {:#x}..{:#x}",
        math.base,
        math.end
    );
    let base = prepared.reservations[package_import.image_index].base;
    assert_eq!(
        memory
            .read_u64(base + u64::from(package_import.iat_rva))
            .expect("the consumer IAT slot is mapped"),
        target_address
    );
}

fn assert_codecvt_cells(prepared: &PreparedModuleLoad, memory: &mut GuestMemory) {
    let mut addresses = BTreeSet::new();
    for import in prepared
        .diagnostics
        .imports
        .iter()
        .filter(|import| import.requested_module == "msvcp140_codecvt_ids.dll")
    {
        let ImportDisposition::Service {
            address,
            data: true,
            ..
        } = import.disposition
        else {
            panic!("expected a codecvt data import: {import:?}");
        };
        assert!(addresses.insert(address), "duplicate codecvt cell address");
        let iat = prepared.reservations[import.image_index].base + u64::from(import.iat_rva);
        let cell = memory
            .read_u64(iat)
            .expect("the codecvt IAT slot is mapped");
        assert_eq!(cell, address);
        assert_eq!(
            memory.read_u64(cell),
            Ok(0),
            "codecvt cell {}",
            import.symbol
        );
        memory.write_u64(cell, addresses.len() as u64).unwrap();
        assert_eq!(memory.read_u64(cell), Ok(addresses.len() as u64));
    }
    assert_eq!(addresses.len(), 4);
}

#[test]
fn invalid_tls_base_keeps_codecvt_cells_usable_on_retry() {
    let roots = ["msvc-codecvt-ids.exe"];
    let store = store_of(&[(roots[0], CODECVT)]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let invalid_base = TLS_BASE + 1;

    let error = prepare_runtime_load(
        &store,
        &roots,
        arena(),
        &occupied(),
        &mut services,
        invalid_base,
        &mut memory,
    )
    .expect_err("an unaligned TLS base must refuse preparation");
    assert!(matches!(
        error,
        RuntimeLoadPreparationError::Tls(ModuleTlsError::InvalidThreadTlsBase { thread_tls_base })
            if thread_tls_base == invalid_base
    ));
    assert_eq!(
        memory.read_u8(ARENA_BASE),
        Err(MemoryError::UnmappedAddress(ARENA_BASE))
    );

    let prepared = prepare_runtime_load(
        &store,
        &roots,
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("retry with an aligned TLS base");
    assert_codecvt_cells(&prepared, &mut memory);
}

#[test]
fn exhausted_tls_slots_keep_codecvt_cells_usable_on_retry() {
    let roots = ["msvc-codecvt-ids.exe", "xenora_math.dll"];
    let store = store_of(&[(roots[0], CODECVT), (roots[1], MATH)]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let existing_tls_data = TLS_BASE + TLS_SIZE;
    memory
        .map_region(
            TLS_BASE,
            TLS_SIZE as usize * 2,
            MemoryPermissions::READ_WRITE,
        )
        .unwrap();
    let occupied = [AddressInterval::new(TLS_BASE, existing_tls_data + TLS_SIZE)];
    for offset in (0..TLS_SIZE).step_by(8) {
        memory
            .write_u64(TLS_BASE + offset, existing_tls_data + offset)
            .unwrap();
    }

    let error = prepare_runtime_load(
        &store,
        &roots,
        arena(),
        &occupied,
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect_err("math needs a free TLS slot");
    assert!(matches!(
        error,
        RuntimeLoadPreparationError::Tls(ModuleTlsError::ThreadTlsSlotsExhausted {
            needed: 1,
            free: 0
        })
    ));
    assert_eq!(
        memory.read_u8(ARENA_BASE),
        Err(MemoryError::UnmappedAddress(ARENA_BASE))
    );
    for offset in (0..TLS_SIZE).step_by(8) {
        assert_eq!(
            memory.read_u64(TLS_BASE + offset),
            Ok(existing_tls_data + offset)
        );
    }

    let free_slot = TLS_BASE + TLS_SIZE - 8;
    memory.write_u64(free_slot, 0).unwrap();
    let prepared = prepare_runtime_load(
        &store,
        &roots,
        arena(),
        &occupied,
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("retry with one free TLS slot");
    assert_codecvt_cells(&prepared, &mut memory);
    let tls = prepared
        .tls
        .iter()
        .find_map(|report| report.prepared.as_ref())
        .unwrap();
    assert_eq!(u64::from(tls.tls_index), (free_slot - TLS_BASE) / 8);
    let storage = tls.storage.expect("the math DLL has a TLS template");
    assert_eq!(memory.read_u64(free_slot), Ok(storage.base));
    let mut template = [0; 8];
    memory.read_bytes(storage.base, &mut template).unwrap();
    assert_eq!(template, [1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn self_referential_cycle_fails_on_binding_not_circularity() {
    // The chain image imports `xenora_math.dll`; storing those bytes under
    // that identity makes the import self-referential without new binaries.
    // Circularity itself is no longer a refusal — but this binary does not
    // export the symbols it imports, so preparation fails on unresolved
    // imports exactly as Windows would, never on a circular diagnosis.
    let store = store_of(&[("xenora_math.dll", CHAIN)]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let error = prepare_runtime_load(
        &store,
        &["xenora_math.dll"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect_err("the binary does not export what it imports from itself");
    assert!(
        matches!(error, RuntimeLoadPreparationError::UnresolvedImports(_)),
        "the failure must be binding-level, not circular: {error:?}"
    );
}

#[test]
fn service_module_name_collision_is_refused_at_admission() {
    let services = registry();
    let mut store = ProvisionedModuleStore::new();
    let error = store
        .insert("kernel32.dll", MATH, &services)
        .expect_err("a provisioned module may not own a service module name");
    assert!(
        matches!(error, ModuleStoreError::ServiceNameCollision { .. }),
        "unexpected collision diagnostic: {error:?}"
    );
    assert!(store.is_empty());
}

#[test]
fn active_service_alias_collision_rejects_a_selected_dependency_before_mapping() {
    let store = store_of(&[
        ("Xenora_Math.DLL", MATH),
        ("xenora_chain.dll", CHAIN),
        ("multidll-consumer.exe", CONSUMER),
    ]);
    let mut services = registry();
    services
        .try_alias("XENORA_MATH.dll", "kernel32.dll", "ExitProcess")
        .unwrap();
    let mut memory = GuestMemory::new();
    let sentinel = 0x4_0000_0000;
    memory
        .map_region_with_data(
            sentinel,
            8,
            MemoryPermissions::READ_WRITE,
            &1u64.to_le_bytes(),
        )
        .unwrap();

    let Err(error) = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    ) else {
        panic!("a selected package dependency cannot share an active service alias");
    };
    assert!(
        matches!(
            error,
            RuntimeLoadPreparationError::ServiceNameCollision { ref name, ref canonical_name }
                if name == "Xenora_Math.DLL" && canonical_name == "xenora_math.dll"
        ),
        "unexpected collision: {error:?}"
    );
    assert_eq!(memory.read_u64(sentinel), Ok(1));
    assert_eq!(
        memory.read_u8(ARENA_BASE),
        Err(MemoryError::UnmappedAddress(ARENA_BASE))
    );
    assert_eq!(
        memory.read_u64(TLS_BASE),
        Err(MemoryError::UnmappedAddress(TLS_BASE))
    );
}

#[test]
fn active_service_ordinal_collision_does_not_prevent_unrelated_preparation() {
    let store = store_of(&[("Ordinal_Only.DLL", MATH), ("xenora_math.dll", MATH)]);
    let mut services = registry();
    services
        .try_register(
            "ordinal_only.dll",
            ImportName::Ordinal(17),
            ServiceStatus::Implemented,
            std::sync::Arc::new(|_, _, _| Ok(17)),
        )
        .unwrap();
    let mut memory = GuestMemory::new();
    let Err(error) = prepare_runtime_load(
        &store,
        &["ordinal_only.dll"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    ) else {
        panic!("an ordinal-only service owns its module identity");
    };
    assert!(
        matches!(
            error,
            RuntimeLoadPreparationError::ServiceNameCollision { ref name, ref canonical_name }
                if name == "Ordinal_Only.DLL" && canonical_name == "ordinal_only.dll"
        ),
        "unexpected collision: {error:?}"
    );
    assert_eq!(
        memory.read_u8(ARENA_BASE),
        Err(MemoryError::UnmappedAddress(ARENA_BASE))
    );

    let unrelated = prepare_runtime_load(
        &store,
        &["xenora_math.dll"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("an unselected provisioned collision must remain dormant");
    assert_eq!(unrelated.graph.modules().len(), 1);
    assert_eq!(
        unrelated.graph.modules()[0].canonical_file_name,
        "xenora_math.dll"
    );
}

#[test]
fn unresolved_import_leaves_caller_memory_unchanged() {
    let store = store_of(&[
        ("multidll-consumer.exe", CONSUMER),
        ("xenora_math.dll", MATH),
    ]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let sentinel = 0x4_0000_0000;
    memory
        .map_region_with_data(
            sentinel,
            8,
            MemoryPermissions::READ_WRITE,
            &0xA5A5_A5A5_A5A5_A5A5u64.to_le_bytes(),
        )
        .expect("the sentinel is mapped");

    let error = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect_err("the missing middle provider must refuse the load");
    assert!(
        matches!(
            error,
            RuntimeLoadPreparationError::UnresolvedImports(ref diagnostics)
                if diagnostics
                    .unresolved_imports()
                    .any(|import| import.requested_module == "xenora_chain.dll")
        ),
        "unexpected unresolved diagnostic: {error:?}"
    );
    assert_eq!(
        memory
            .read_u64(sentinel)
            .expect("the sentinel remains readable"),
        0xA5A5_A5A5_A5A5_A5A5
    );
}

#[test]
fn placement_avoids_existing_regions_and_reservations() {
    let store = store_of(&[("xenora_math.dll", MATH), ("xenora_chain.dll", CHAIN)]);
    let mut services = registry();
    let mut memory = GuestMemory::new();
    let blocker = AddressInterval::new(ARENA_BASE, ARENA_BASE + 0x1000);
    memory
        .map_region(blocker.start, 0x1000, MemoryPermissions::READ_WRITE)
        .expect("the blocker is mapped");
    let mut occupied = occupied();
    occupied.push(blocker);

    let prepared = prepare_runtime_load(
        &store,
        &["xenora_chain.dll"],
        arena(),
        &occupied,
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("placement avoids the blocker");

    for reservation in &prepared.reservations {
        assert!(
            reservation.base >= blocker.end || reservation.end <= blocker.start,
            "reservation {:?} overlaps the blocker {:?}",
            reservation,
            blocker
        );
    }
}

#[test]
fn malformed_duplicate_and_budget_inputs_are_refused() {
    let services = registry();
    let mut store = ProvisionedModuleStore::new();
    assert!(
        matches!(
            store.insert("bad.dll", &b"not a PE image"[..], &services),
            Err(ModuleStoreError::InvalidImage { .. })
        ),
        "malformed bytes must not enter the store"
    );

    store.insert("xenora_math.dll", MATH, &services).unwrap();
    let before = store.total_bytes();
    assert_eq!(
        store.remaining_budget(),
        xenora_loader::MAX_PROVISIONED_TOTAL_BYTES - before
    );
    assert!(
        matches!(
            store.insert("XENORA_MATH.DLL", MATH, &services),
            Err(ModuleStoreError::DuplicateModule { .. })
        ),
        "canonical identities must be unique"
    );

    for index in 0..xenora_loader::MAX_PROVISIONED_MODULES - 1 {
        let name = format!("module-{index:03}.dll");
        store.insert(name, MATH, &services).unwrap();
    }
    assert!(
        matches!(
            store.insert("one-too-many.dll", MATH, &services),
            Err(ModuleStoreError::TooManyModules { .. })
        ),
        "the store count is bounded"
    );
}

#[test]
fn incomplete_directories_are_rejected_without_claiming_the_module_identity() {
    const DEPENDENCY: &str = "xenora_chain.dll";
    let mut services = registry();
    let mut store = store_of(&[
        ("multidll-consumer.exe", CONSUMER),
        ("xenora_math.dll", MATH),
    ]);
    let before = (store.len(), store.total_bytes(), store.remaining_budget());

    // The first two PE32+ data directories are exports and ordinary imports.
    // Preserve the original provider and directory RVAs and shorten one
    // declared directory at a time so even its first record is incomplete.
    let pe_offset = u32::from_le_bytes(CHAIN[0x3c..0x40].try_into().unwrap()) as usize;
    for (index, is_import) in [(0, false), (1, true)] {
        let directory = pe_offset + 24 + 112 + 8 * index;
        let rva = u32::from_le_bytes(CHAIN[directory..directory + 4].try_into().unwrap());
        assert_ne!(rva, 0);
        let mut bytes = CHAIN.to_vec();
        bytes[directory + 4..directory + 8].copy_from_slice(&1u32.to_le_bytes());

        let graph = ModuleGraph::build(&[PackageModule {
            file_name: DEPENDENCY,
            bytes: &bytes,
        }])
        .expect("static inspection still returns a partial graph");
        assert!(!graph.inspection_is_complete());
        let node = &graph.modules()[0];
        let error = store
            .insert(DEPENDENCY, bytes, &services)
            .expect_err("the runtime store needs complete tables");
        if is_import {
            let expected = ImportTableError::ImportDirectoryEnd { rva: rva + 1 };
            assert_eq!(node.import_error, Some(expected));
            assert!(matches!(
                error,
                ModuleStoreError::InvalidImportTable { ref name, source }
                    if name == DEPENDENCY && source == expected
            ));
        } else {
            let expected = ExportTableError::ExportDirectoryEnd { rva: rva + 1 };
            assert_eq!(node.export_error, Some(expected));
            assert!(matches!(
                error,
                ModuleStoreError::InvalidExportTable { ref name, source }
                    if name == DEPENDENCY && source == expected
            ));
        }
        assert!(store.get(DEPENDENCY).is_none());
        assert_eq!(
            (store.len(), store.total_bytes(), store.remaining_budget()),
            before
        );
    }

    let mut memory = GuestMemory::new();
    let error = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect_err("a rejected dependency is still missing from the store");
    assert!(matches!(
        error,
        RuntimeLoadPreparationError::UnresolvedImports(ref diagnostics)
            if diagnostics.unresolved_imports().any(|entry| matches!(
                &entry.disposition,
                ImportDisposition::Unresolved(ImportFailure::MissingModule { module })
                    if module == DEPENDENCY
            ))
    ));

    store.insert(DEPENDENCY, CHAIN, &services).unwrap();
    assert_eq!(store.get(DEPENDENCY).unwrap().bytes(), CHAIN);
    let prepared = prepare_runtime_load(
        &store,
        &["multidll-consumer.exe"],
        arena(),
        &occupied(),
        &mut services,
        TLS_BASE,
        &mut memory,
    )
    .expect("the valid dependency can claim the previously rejected name");
    assert_eq!(prepared.reservations.len(), 3);
}
