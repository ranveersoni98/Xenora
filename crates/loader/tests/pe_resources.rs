// SPDX-License-Identifier: GPL-3.0-or-later

//! Original PE resource fixtures and checked loader/DBT readback.

use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::pe::resources::{
    ResourceError, ResourceIdentifier, ResourceTable,
    manifest::read_manifest,
    strings::{string_location, string_slot},
    version::{VersionInfo, VersionValueKind},
};
use xenora_loader::{
    CpuState, DbtEngine, ExitReason, GuestMemory, ImportRegistry, ParsedPe, ProvisionedModuleStore,
    Register, apply_relocations, prepare_runtime_load,
};

const EXE: &[u8] = include_bytes!("../../../fixtures/pe/resources/resources.exe");
const DLL: &[u8] = include_bytes!("../../../fixtures/pe/resources/resources.dll");
const DIRECTORY_ENTRY: usize = 0x98 + 128;
const DIRECTORY_FILE: usize = 0x440;
const ROOT_RVA: u32 = 0x2040;
const ID_FLAG: u32 = 0x8000_0000;
const HELPER_RVA: u64 = 0x1010;

fn id(value: u32) -> ResourceIdentifier {
    ResourceIdentifier::Id(value)
}

fn name(value: &str) -> ResourceIdentifier {
    ResourceIdentifier::Name(value.encode_utf16().collect())
}

fn u32_at(file: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(file[offset..offset + 4].try_into().unwrap())
}

fn set_u32(file: &mut [u8], offset: usize, value: u32) {
    file[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_u16(file: &mut [u8], offset: usize, value: u16) {
    file[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn table(file: &[u8]) -> ResourceTable {
    ResourceTable::parse(file)
        .unwrap()
        .expect("resource directory")
}

fn payload<'a>(
    table: &ResourceTable,
    file: &'a [u8],
    resource_type: &ResourceIdentifier,
    resource_name: &ResourceIdentifier,
    language: u16,
) -> &'a [u8] {
    table
        .find(resource_type, resource_name, language)
        .unwrap()
        .payload(file)
        .unwrap()
}

#[test]
fn exact_names_identifiers_and_language_leaves() {
    for (file, label) in [(EXE, "EXE"), (DLL, "DLL")] {
        let table = table(file);
        assert_eq!(table.directory_rva, ROOT_RVA);
        assert_eq!(
            table
                .types
                .iter()
                .map(|ty| ty.identifier.clone())
                .collect::<Vec<_>>(),
            [name("CUSTOM"), id(6), id(10), id(16), id(24)]
        );
        let names = &table.types[0].names;
        assert_eq!(names[0].identifier, name("Résumé"));
        assert_eq!(names[1].identifier, id(17));
        assert_eq!(
            names[0]
                .languages
                .iter()
                .map(|entry| entry.language)
                .collect::<Vec<_>>(),
            [0x409, 0x40c]
        );
        let count: usize = table
            .types
            .iter()
            .flat_map(|ty| &ty.names)
            .map(|entry| entry.languages.len())
            .sum();
        assert_eq!(count, 9);
        assert_eq!(
            payload(&table, file, &name("CUSTOM"), &name("Résumé"), 0x409),
            format!("{label} named English").as_bytes()
        );
        assert_eq!(
            payload(&table, file, &name("CUSTOM"), &name("Résumé"), 0x40c),
            format!("{label} named French").as_bytes()
        );
        assert_eq!(
            payload(&table, file, &name("CUSTOM"), &id(17), 0x409),
            format!("{label} mixed ID").as_bytes()
        );
        assert_eq!(
            payload(&table, file, &id(10), &name("BLOB"), 0x409),
            format!("{label} mixed name").as_bytes()
        );
        let mut english = label.as_bytes().to_vec();
        english.extend_from_slice(b"\0English\xff");
        let mut french = label.as_bytes().to_vec();
        french.extend_from_slice(b"\0French\xfe");
        assert_eq!(payload(&table, file, &id(10), &id(101), 0x409), english);
        assert_eq!(payload(&table, file, &id(10), &id(101), 0x40c), french);
        assert!(table.find(&id(10), &id(101), 0x411).is_none());
        assert!(table.find(&id(10), &id(102), 0x409).is_none());
        assert_eq!(
            table
                .find(&name("CUSTOM"), &name("Résumé"), 0x409)
                .unwrap()
                .code_page,
            65001
        );
    }
}

#[test]
fn read_counted_strings_version_and_manifest_from_both_images() {
    for (file, label, manifest_id, file_type) in [(EXE, "EXE", 1, 1), (DLL, "DLL", 2, 2)] {
        let table = table(file);
        let strings = payload(&table, file, &id(6), &id(2), 0x409);
        for (string_id, expected) in [
            (16, format!("{label} greeting")),
            (17, String::new()),
            (18, "Café 🌿".to_owned()),
            (31, format!("{label} final")),
        ] {
            let (block, slot) = string_location(string_id).unwrap();
            assert_eq!(block, 2);
            let value = string_slot(strings, slot).unwrap();
            assert_eq!(String::from_utf16(&value.units).unwrap(), expected);
            assert_eq!(
                u16::from_le_bytes(
                    strings[value.byte_offset - 2..value.byte_offset]
                        .try_into()
                        .unwrap()
                ) as usize,
                value.units.len()
            );
        }

        let bytes = payload(&table, file, &id(16), &id(1), 0x409);
        let info = VersionInfo::parse(bytes).unwrap();
        let fixed = info.query("\\").unwrap().unwrap();
        assert_eq!(fixed.kind, VersionValueKind::Binary);
        assert_eq!(fixed.byte_len, 52);
        let words: Vec<u32> = bytes[fixed.offset..fixed.offset + fixed.byte_len]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        assert_eq!(words[0], 0xfeef04bd);
        assert_eq!(
            &words[2..6],
            &[0x00010002, 0x00030004, 0x00050006, 0x00070008]
        );
        assert_eq!(words[9], file_type);
        let translation = info.query("\\VarFileInfo\\Translation").unwrap().unwrap();
        assert_eq!(
            &bytes[translation.offset..translation.offset + translation.byte_len],
            &[9, 4, 0xb0, 4]
        );
        let value = info
            .query("\\StringFileInfo\\040904b0\\FileDescription")
            .unwrap()
            .unwrap();
        assert_eq!(value.kind, VersionValueKind::Utf16);
        let units: Vec<u16> = bytes[value.offset..value.offset + value.byte_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|word| u16::from_le_bytes(*word))
            .collect();
        assert_eq!(
            String::from_utf16(&units).unwrap(),
            format!("Xenora {label} resource fixture\0")
        );
        assert!(
            info.query("\\StringFileInfo\\040c04b0\\FileDescription")
                .unwrap()
                .is_none()
        );

        let manifest =
            read_manifest(payload(&table, file, &id(24), &id(manifest_id), 0x409)).unwrap();
        assert_eq!(manifest.name, format!("Xenora.Resources.{label}"));
        assert_eq!(manifest.version, [1, 2, 3, 4]);
        assert_eq!(manifest.processor_architecture.as_deref(), Some("amd64"));
    }
}

fn first_directory(file: &[u8]) -> usize {
    DIRECTORY_FILE + (u32_at(file, DIRECTORY_FILE + 20) & !ID_FLAG) as usize
}

fn first_language_directory(file: &[u8]) -> usize {
    DIRECTORY_FILE + (u32_at(file, first_directory(file) + 20) & !ID_FLAG) as usize
}

fn first_descriptor(file: &[u8]) -> usize {
    DIRECTORY_FILE + u32_at(file, first_language_directory(file) + 20) as usize
}

#[test]
fn absent_directory_distinct_from_invalid_directory() {
    let mut file = EXE.to_vec();
    set_u32(&mut file, DIRECTORY_ENTRY, 0);
    assert_eq!(
        ResourceTable::parse(&file),
        Err(ResourceError::InvalidDirectory)
    );
    set_u32(&mut file, DIRECTORY_ENTRY + 4, 0);
    assert_eq!(ResourceTable::parse(&file).unwrap(), None);
    set_u32(&mut file, 0x98 + 108, 2);
    set_u32(&mut file, DIRECTORY_ENTRY, ROOT_RVA);
    assert_eq!(ResourceTable::parse(&file).unwrap(), None);
    set_u32(&mut file, 0x98 + 108, 17);
    assert_eq!(
        ResourceTable::parse(&file),
        Err(ResourceError::InvalidDirectory)
    );
    let mut file = EXE.to_vec();
    set_u32(&mut file, DIRECTORY_ENTRY, ROOT_RVA + 1);
    assert_eq!(
        ResourceTable::parse(&file),
        Err(ResourceError::InvalidDirectory)
    );
}

#[test]
fn payload_rvas_are_independent_of_directory_extent() {
    let mut file = EXE.to_vec();
    let first_data = first_descriptor(&file);
    let first_payload = u32_at(&file, first_data);
    // The directory contains the header, names and data descriptors, while
    // every payload begins at or beyond its declared end.
    set_u32(&mut file, DIRECTORY_ENTRY + 4, first_payload - ROOT_RVA);
    let parsed = table(&file);
    assert_eq!(
        payload(&parsed, &file, &id(10), &id(101), 0x40c),
        b"EXE\0French\xfe"
    );
    // Valid empty resource with an otherwise backed RVA.
    set_u32(&mut file, first_data + 4, 0);
    let parsed = table(&file);
    assert_eq!(
        payload(&parsed, &file, &name("CUSTOM"), &name("Résumé"), 0x409),
        b""
    );
}

#[test]
fn declared_directory_and_entry_budgets_are_enforced() {
    let mut file = EXE.to_vec();
    set_u32(
        &mut file,
        DIRECTORY_ENTRY + 4,
        xenora_loader::pe::resources::MAX_RESOURCE_DIRECTORY_BYTES as u32 + 1,
    );
    assert_eq!(
        ResourceTable::parse(&file),
        Err(ResourceError::BudgetExceeded("directory bytes"))
    );
    let mut file = EXE.to_vec();
    set_u16(&mut file, DIRECTORY_FILE + 12, u16::MAX);
    set_u16(&mut file, DIRECTORY_FILE + 14, u16::MAX);
    assert_eq!(
        ResourceTable::parse(&file),
        Err(ResourceError::BudgetExceeded("entries"))
    );
}

#[test]
fn rejects_truncated_directory_and_unbacked_payload_ranges() {
    for size in [1, 15, 16, 55, 100, 300] {
        let mut file = EXE.to_vec();
        set_u32(&mut file, DIRECTORY_ENTRY + 4, size);
        assert!(ResourceTable::parse(&file).is_err(), "size={size}");
    }
    for (rva, size) in [(0, 1), (0xfffffff0, 0x40), (0x3ff0, 0x20), (0x2ff0, 0x18)] {
        let mut file = EXE.to_vec();
        let descriptor = first_descriptor(&file);
        set_u32(&mut file, descriptor, rva);
        set_u32(&mut file, descriptor + 4, size);
        assert_eq!(
            ResourceTable::parse(&file),
            Err(ResourceError::UnbackedRange { rva, size })
        );
    }
    // Point into the root directory itself (file-backed but metadata).
    let mut file = EXE.to_vec();
    let descriptor = first_descriptor(&file);
    set_u32(&mut file, descriptor, ROOT_RVA + 4);
    assert!(matches!(
        ResourceTable::parse(&file),
        Err(ResourceError::InvalidMetadata { .. })
    ));
}

#[test]
fn rejects_invalid_tree_targets_names_and_languages() {
    let first_name = DIRECTORY_FILE + (u32_at(EXE, DIRECTORY_FILE + 16) & !ID_FLAG) as usize;
    let first_type = first_directory(EXE);
    let first_language = first_language_directory(EXE);
    let first_data = first_descriptor(EXE);
    for (offset, new_value) in [
        (DIRECTORY_FILE, 1),                         // reserved directory characteristics
        (DIRECTORY_FILE + 20, ID_FLAG),              // cycle to root
        (DIRECTORY_FILE + 20, ID_FLAG | 1),          // misaligned directory
        (DIRECTORY_FILE + 20, 0),                    // leaf at wrong depth
        (DIRECTORY_FILE + 16, 5),                    // numeric entry in named partition
        (DIRECTORY_FILE + 16, ID_FLAG | 0x7ffffffc), // missing name
        (first_type + 28, u32_at(EXE, first_type + 20)), // shared child directory
        (first_language + 16, 0x10000),              // LANGID overflows
        (first_language + 24, 0x409),                // duplicate language
        (first_language + 20, ID_FLAG | 0x20),       // directory at language depth
        (first_language + 20, 0x7ffffffc),           // missing descriptor
        (first_data + 12, 1),                        // reserved descriptor field
    ] {
        let mut file = EXE.to_vec();
        set_u32(&mut file, offset, new_value);
        assert!(
            ResourceTable::parse(&file).is_err(),
            "offset={offset:#x}, value={new_value:#x}"
        );
    }
    let mut file = EXE.to_vec();
    set_u16(&mut file, first_name, 65535);
    assert!(ResourceTable::parse(&file).is_err());
    let mut file = EXE.to_vec();
    set_u16(&mut file, first_name, 1);
    set_u16(&mut file, first_name + 2, 0xd800);
    assert!(ResourceTable::parse(&file).is_err());
}

fn read_with_guest_helper(memory: &mut GuestMemory, base: u64, rva: u32, expected: [u8; 4]) {
    let address = base + u64::from(rva);
    let mut actual = [0; 4];
    memory.read_bytes(address, &mut actual).unwrap();
    assert_eq!(actual, expected);
    let mut cpu = CpuState::new(base + HELPER_RVA, 0);
    cpu.set(Register::Rcx, address);
    let mut dbt = DbtEngine::new(64 * 1024).unwrap();
    let result = dbt.run(&mut cpu, memory, 32);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert!(dbt.metrics.native_bytes_emitted > 0);
    assert!(dbt.metrics.dbt_dispatches > 0);
    assert_eq!(dbt.metrics.interpreter_fallbacks, 0);
    assert_eq!(
        result.final_state.get(Register::Rax),
        u64::from(u32::from_le_bytes(expected))
    );
}

#[test]
fn mapped_exe_and_provisioned_rebased_dll_are_readable_by_arm64_dbt() {
    let pe = ParsedPe::parse(EXE).unwrap();
    let mut image = pe.load_into_memory(EXE).unwrap();
    let exe_table = table(EXE);
    let exe_resource = exe_table.find(&id(10), &id(101), 0x409).unwrap();
    read_with_guest_helper(
        &mut image.memory,
        pe.image_base,
        exe_resource.rva,
        *b"EXE\0",
    );
    read_with_guest_helper(
        &mut image.memory,
        pe.image_base,
        exe_resource.rva + 4,
        *b"Engl",
    );

    // Provision a DLL snapshot, then use the runtime's normal checked mapping
    // and relocation preparation. Its preferred base is outside the arena.
    let mut imports = ImportRegistry::new();
    let mut store = ProvisionedModuleStore::new();
    store.insert("resources.dll", DLL, &imports).unwrap();
    let provisioned = store.get("resources.dll").unwrap().bytes();
    let dll_table = table(provisioned);
    let dll_resource = dll_table.find(&id(10), &id(101), 0x40c).unwrap();
    let prepared = prepare_runtime_load(
        &store,
        &["resources.dll"],
        ModuleLayoutArena {
            base: 0x1_a000_0000,
            size: 0x10000,
        },
        &[],
        &mut imports,
        0x3_0000_0000,
        &mut image.memory,
    )
    .unwrap();
    let base = prepared.reservations[0].base;
    assert_ne!(base, ParsedPe::parse(DLL).unwrap().image_base);
    assert_eq!(prepared.relocations[0].applied_dir64, 1);
    assert_eq!(
        image.memory.read_u64(base + 0x3000).unwrap(),
        base + u64::from(ROOT_RVA)
    );
    read_with_guest_helper(&mut image.memory, base, dll_resource.rva, *b"DLL\0");
    read_with_guest_helper(&mut image.memory, base, dll_resource.rva + 4, *b"Fren");

    let mut actual = vec![0; dll_resource.size as usize];
    image
        .memory
        .read_bytes(base + u64::from(dll_resource.rva), &mut actual)
        .unwrap();
    assert_eq!(actual, b"DLL\0French\xfe");

    // No resource mutation during applying an independent base relocation.
    let mut other = GuestMemory::new();
    let dll_pe = ParsedPe::parse(DLL).unwrap();
    let other_base = 0x1_b000_0000;
    dll_pe.map_into_memory(DLL, &mut other, other_base).unwrap();
    assert_eq!(
        apply_relocations(&dll_pe, DLL, other_base, &mut other)
            .unwrap()
            .applied_dir64,
        1
    );
    assert_eq!(
        other.read_u64(other_base + 0x3000).unwrap(),
        other_base + u64::from(ROOT_RVA)
    );
    read_with_guest_helper(&mut other, other_base, dll_resource.rva, *b"DLL\0");
}
