// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicitly registered Win32 resource handlers exercised with original x64
//! CALL [RIP+IAT] and callback code through the native ARM64 DBT. The same
//! loader prepares the original EXE/DLL images as rebased guest mappings.

use std::sync::Arc;
use xenora_loader::import_table::ImportName;
use xenora_loader::module_layout::ModuleLayoutArena;
use xenora_loader::pe::resources::guest::ResourceRuntime;
use xenora_loader::{
    CpuState, DbtEngine, ExitReason, GuestMemory, ImportRegistry, MemoryPermissions, MockClock,
    ProvisionedModuleStore, Register, ServicesState, prepare_runtime_load,
    register_standard_services,
};

const EXE: &[u8] = include_bytes!("../../../fixtures/pe/resources/resources.exe");
const DLL: &[u8] = include_bytes!("../../../fixtures/pe/resources/resources.dll");
const CODE: u64 = 0x2000_0000;
const IAT: u64 = 0x2001_0000;
const STACK: u64 = 0x3000_0000;
const DATA: u64 = 0x4000_0000;
const TEB: u64 = 0x5000_0000;
const TEB2: u64 = TEB + 0x10000;
const CALLBACK_TYPES: u64 = CODE + 0x800;
const CALLBACK_NAMES: u64 = CODE + 0x840;
const CALLBACK_STOP: u64 = CODE + 0x880;
const GUEST_READ: u64 = CODE + 0x8c0;
const CALLBACK_LANGUAGES: u64 = CODE + 0x900;
const HIGH_CONTEXT: u64 = 0x2_3456_0000;

const SERVICES: &[(&str, &str)] = &[
    ("kernel32.dll", "FindResourceA"),
    ("kernel32.dll", "FindResourceW"),
    ("kernel32.dll", "FindResourceExA"),
    ("kernel32.dll", "FindResourceExW"),
    ("kernel32.dll", "LoadResource"),
    ("kernel32.dll", "LockResource"),
    ("kernel32.dll", "SizeofResource"),
    ("user32.dll", "LoadStringA"),
    ("user32.dll", "LoadStringW"),
    ("kernel32.dll", "EnumResourceTypesA"),
    ("kernel32.dll", "EnumResourceTypesW"),
    ("kernel32.dll", "EnumResourceNamesA"),
    ("kernel32.dll", "EnumResourceNamesW"),
    ("kernel32.dll", "EnumResourceLanguagesA"),
    ("kernel32.dll", "EnumResourceLanguagesW"),
    ("version.dll", "GetFileVersionInfoSizeA"),
    ("version.dll", "GetFileVersionInfoSizeW"),
    ("version.dll", "GetFileVersionInfoA"),
    ("version.dll", "GetFileVersionInfoW"),
    ("version.dll", "VerQueryValueA"),
    ("version.dll", "VerQueryValueW"),
    ("kernel32.dll", "CreateActCtxA"),
    ("kernel32.dll", "CreateActCtxW"),
    ("kernel32.dll", "ActivateActCtx"),
    ("kernel32.dll", "DeactivateActCtx"),
    ("kernel32.dll", "GetCurrentActCtx"),
    ("kernel32.dll", "AddRefActCtx"),
    ("kernel32.dll", "ReleaseActCtx"),
    ("kernel32.dll", "GetLastError"),
];

struct Guest {
    runtime: Arc<ResourceRuntime>,
    state: Arc<ServicesState>,
    memory: GuestMemory,
    engine: DbtEngine,
    exe_base: u64,
    dll_base: u64,
    teb: u64,
}

impl Guest {
    fn new() -> Self {
        Self::new_with_exe(EXE)
    }

    fn new_with_exe(exe: &[u8]) -> Self {
        let runtime = Arc::new(ResourceRuntime::new());
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        runtime.register(&mut registry, &state);

        let mut store = ProvisionedModuleStore::new();
        store.insert("resources.exe", exe, &registry).unwrap();
        store.insert("resources.dll", DLL, &registry).unwrap();
        let mut memory = GuestMemory::new();
        let prepared = prepare_runtime_load(
            &store,
            &["resources.exe", "resources.dll"],
            ModuleLayoutArena {
                base: 0x1_a000_0000,
                size: 0x20000,
            },
            &[],
            &mut registry,
            0x3_0000_0000,
            &mut memory,
        )
        .unwrap();
        let exe_base = prepared.reservations[0].base;
        let dll_base = prepared.reservations[1].base;
        assert_ne!(exe_base, 0x140000000);
        assert_ne!(dll_base, 0x180000000);
        assert_eq!(prepared.relocations[0].applied_dir64, 1);
        assert_eq!(prepared.relocations[1].applied_dir64, 1);
        runtime
            .mount_image(exe_base, "resources.exe", Arc::from(exe), true)
            .unwrap();
        runtime
            .mount_image(dll_base, "resources.dll", Arc::from(DLL), false)
            .unwrap();
        state.set_provisioned_modules(store);

        memory
            .map_region(IAT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(STACK, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(DATA, 0x10000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(HIGH_CONTEXT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        // Each original call site is CALL [RIP+disp32]; HLT. Import binding
        // fills the IAT with a real registry trampoline, not an emulated
        // service return value.
        let mut code = vec![0xcc; 0x1000];
        for (index, (module, symbol)) in SERVICES.iter().enumerate() {
            let site = index * 16;
            let slot = IAT + (index * 8) as u64;
            let displacement =
                i32::try_from(slot as i64 - (CODE + site as u64 + 6) as i64).unwrap();
            code[site..site + 2].copy_from_slice(&[0xff, 0x15]);
            code[site + 2..site + 6].copy_from_slice(&displacement.to_le_bytes());
            code[site + 6] = 0xf4;
            registry
                .bind_slot(
                    module,
                    &ImportName::Name((*symbol).to_owned()),
                    slot,
                    &mut memory,
                )
                .unwrap();
        }

        // Type callback: record identifier RDX and module RCX into the
        // array at context R8, increment its count, return TRUE.
        let types = [
            0x49, 0x8b, 0x00, // mov rax,[r8]
            0x49, 0x89, 0x54, 0xc0, 0x08, // mov [r8+rax*8+8],rdx
            0x49, 0x89, 0x48, 0x50, // mov [r8+0x50],rcx
            0x48, 0xff, 0xc0, // inc rax
            0x49, 0x89, 0x00, // mov [r8],rax
            0xb8, 1, 0, 0, 0,    // mov eax,1
            0xc3, // ret
        ];
        // Name callback: same record, with context R9 and name R8; also
        // record original type RDX.
        let names = [
            0x49, 0x8b, 0x01, // mov rax,[r9]
            0x4d, 0x89, 0x44, 0xc1, 0x08, // mov [r9+rax*8+8],r8
            0x49, 0x89, 0x51, 0x50, // mov [r9+0x50],rdx
            0x49, 0x89, 0x49, 0x58, // mov [r9+0x58],rcx
            0x48, 0xff, 0xc0, // inc rax
            0x49, 0x89, 0x01, // mov [r9],rax
            0xb8, 1, 0, 0, 0,    // mov eax,1
            0xc3, // ret
        ];
        // Language callback: Win64's fifth argument lives at [rsp+40].
        // Use an address above 4 GiB, record all four register arguments,
        // then deliberately clobber the fifth slot. The next callback must
        // receive exactly the original full-width LPARAM again.
        let languages = [
            0x48, 0x8b, 0x44, 0x24, 0x28, // mov rax,[rsp+40]
            0x4c, 0x8b, 0x10, // mov r10,[rax]
            0x4e, 0x89, 0x4c, 0xd0, 0x08, // mov [rax+r10*8+8],r9
            0x48, 0x89, 0x48, 0x50, // mov [rax+0x50],rcx
            0x48, 0x89, 0x50, 0x58, // mov [rax+0x58],rdx
            0x4c, 0x89, 0x40, 0x60, // mov [rax+0x60],r8
            0x49, 0xff, 0xc2, // inc r10
            0x4c, 0x89, 0x10, // mov [rax],r10
            0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0, // mov qword [rsp+40],0
            0xb8, 1, 0, 0, 0,    // mov eax,1
            0xc3, // ret
        ];
        let stop = [
            0x48, 0xb8, 0, 0, 0, 0, 1, 0, 0, 0, // mov rax,0x100000000
            0xc3,
        ];
        for (address, bytes) in [
            (CALLBACK_TYPES, types.as_slice()),
            (CALLBACK_NAMES, names.as_slice()),
            (CALLBACK_STOP, stop.as_slice()),
            (CALLBACK_LANGUAGES, languages.as_slice()),
            (GUEST_READ, &[0x8b, 0x01, 0xf4][..]), // mov eax,[rcx]; hlt
        ] {
            let offset = (address - CODE) as usize;
            code[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        memory
            .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();

        let mut engine = DbtEngine::new(1024 * 1024).unwrap();
        engine.set_import_registry(registry);
        Self {
            runtime,
            state,
            memory,
            engine,
            exe_base,
            dll_base,
            teb: TEB,
        }
    }

    fn run(&mut self, address: u64, args: [u64; 4]) -> u64 {
        let mut cpu = CpuState::new(address, STACK + 0xff00);
        cpu.gs_base = self.teb;
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
        let dispatches = self.engine.metrics.dbt_dispatches;
        let fallbacks = self.engine.metrics.interpreter_fallbacks;
        let result = self.engine.run(&mut cpu, &mut self.memory, 100_000);
        assert_eq!(result.exit_reason, ExitReason::Halt, "site {address:#x}");
        assert!(self.engine.metrics.native_bytes_emitted > 0);
        assert!(self.engine.metrics.dbt_dispatches > dispatches);
        assert_eq!(self.engine.metrics.interpreter_fallbacks, fallbacks);
        result.final_state.get(Register::Rax)
    }

    fn call(&mut self, symbol: &str, args: [u64; 4]) -> u64 {
        self.call_with_callbacks(symbol, args, 0)
    }

    fn call_with_callbacks(&mut self, symbol: &str, args: [u64; 4], callbacks: usize) -> u64 {
        let index = SERVICES
            .iter()
            .position(|(_, name)| *name == symbol)
            .unwrap();
        let calls = self.engine.metrics.service_calls;
        let value = self.run(CODE + index as u64 * 16, args);
        // The dispatcher counts the initial service call and each returned
        // guest callback that resumes its task.
        assert_eq!(
            self.engine.metrics.service_calls,
            calls + 1 + callbacks,
            "{symbol}"
        );
        value
    }

    fn call_with_fifth(
        &mut self,
        symbol: &str,
        args: [u64; 4],
        fifth: u64,
        callbacks: usize,
    ) -> u64 {
        // The guest caller's RSP is 16-byte aligned before CALL; the
        // fifth argument is at +32 at the call site (+40 in the callee).
        self.memory.write_u64(STACK + 0xff00 + 32, fifth).unwrap();
        self.call_with_callbacks(symbol, args, callbacks)
    }

    fn error(&mut self) -> u64 {
        let expected = u64::from(self.state.last_error(self.teb));
        let value = self.call("GetLastError", [0; 4]);
        assert_eq!(value, expected);
        value
    }

    fn write_a(&mut self, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        self.memory.write_bytes(address, &bytes).unwrap();
    }

    fn write_w(&mut self, address: u64, text: &str) {
        let bytes: Vec<_> = text
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        self.memory.write_bytes(address, &bytes).unwrap();
    }

    fn bytes(&self, address: u64, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        self.memory.read_bytes(address, &mut bytes).unwrap();
        bytes
    }

    fn wide(&self, address: u64, units: usize) -> Vec<u16> {
        self.bytes(address, units * 2)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect()
    }

    fn u64(&self, address: u64) -> u64 {
        self.memory.read_u64(address).unwrap()
    }
}

#[test]
fn find_load_lock_size_and_module_retirement() {
    let mut guest = Guest::new();
    let h = guest.call("FindResourceW", [0, 101, 10, 0]);
    assert_ne!(h, 0);
    assert_eq!(guest.call("FindResourceA", [guest.exe_base, 101, 10, 0]), h);
    assert_eq!(guest.call("SizeofResource", [0, h, 0, 0]), 12);
    let load = guest.call("LoadResource", [0, h, 0, 0]);
    assert_ne!(load, 0);
    assert_ne!(load, h);
    assert_eq!(guest.call("LoadResource", [guest.exe_base, h, 0, 0]), load);
    let pointer = guest.call("LockResource", [load, 0, 0, 0]);
    assert_eq!(guest.bytes(pointer, 12), b"EXE\0English\xff");
    assert_eq!(
        guest.run(GUEST_READ, [pointer + 4, 0, 0, 0]),
        u64::from(u32::from_le_bytes(*b"Engl"))
    );

    let french = guest.call("FindResourceExW", [guest.dll_base, 10, 101, 0x040c]);
    assert_ne!(french, 0);
    assert_ne!(french, h);
    let french_load = guest.call("LoadResource", [guest.dll_base, french, 0, 0]);
    let french_pointer = guest.call("LockResource", [french_load, 0, 0, 0]);
    assert_eq!(guest.bytes(french_pointer, 11), b"DLL\0French\xfe");
    assert_eq!(
        guest.run(GUEST_READ, [french_pointer + 4, 0, 0, 0]),
        u64::from(u32::from_le_bytes(*b"Fren"))
    );
    assert_eq!(guest.call("SizeofResource", [guest.dll_base, h, 0, 0]), 0);
    assert_eq!(guest.error(), 6);

    guest.write_a(DATA, "#101");
    guest.write_w(DATA + 0x100, "CUSTOM");
    guest.write_w(DATA + 0x200, "Résumé");
    guest.write_a(DATA + 0x300, "CUSTOM");
    guest.write_a(DATA + 0x400, "Résumé");
    assert_eq!(
        guest.call("FindResourceExA", [guest.dll_base, 10, DATA, 0x040c]),
        french
    );
    let named = guest.call("FindResourceExW", [0, DATA + 0x100, DATA + 0x200, 0x040c]);
    assert_ne!(named, 0);
    assert_eq!(
        guest.call("FindResourceExA", [0, DATA + 0x300, DATA + 0x400, 0x040c]),
        named
    );
    let named_load = guest.call("LoadResource", [0, named, 0, 0]);
    let named_address = guest.call("LockResource", [named_load, 0, 0, 0]);
    assert_eq!(guest.bytes(named_address, 16), b"EXE named French");

    for (args, error) in [
        ([0, 112, 101, 0x409], 1813),
        ([0, 10, 102, 0x409], 1814),
        ([0, 10, 101, 0x411], 1815),
        ([0xabc, 10, 101, 0x409], 6),
        ([0, 10, 0xdead0000, 0x409], 998),
    ] {
        assert_eq!(guest.call("FindResourceExW", args), 0);
        assert_eq!(guest.error(), error);
    }
    assert_eq!(guest.call("LockResource", [h, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 6);
    assert!(
        guest
            .runtime
            .retire_image(guest.dll_base, &mut guest.memory)
    );
    assert_eq!(guest.call("LockResource", [french_load, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 6);
    guest
        .runtime
        .mount_image(guest.dll_base, "resources.dll", Arc::from(DLL), false)
        .unwrap();
    let remounted = guest.call("FindResourceExW", [guest.dll_base, 10, 101, 0x40c]);
    assert_ne!(remounted, 0);
    assert_ne!(remounted, french);
    assert_eq!(
        guest.call("LoadResource", [guest.dll_base, french, 0, 0]),
        0
    );
    assert_eq!(guest.error(), 6);
}

#[test]
fn load_string_copy_pointer_and_ansi_boundaries() {
    let mut guest = Guest::new();
    let output = DATA + 0x1000;
    guest.memory.write_bytes(output, &[0xcc; 64]).unwrap();
    assert_eq!(guest.call("LoadStringW", [0, 16, output, 5]), 4);
    assert_eq!(
        guest.wide(output, 5),
        "EXE ".encode_utf16().chain([0]).collect::<Vec<_>>()
    );
    assert_eq!(guest.bytes(output + 10, 1), [0xcc]);
    let cafe: Vec<u16> = "Café 🌿".encode_utf16().collect();
    assert_eq!(
        guest.call("LoadStringW", [guest.dll_base, 18, output, 0]),
        cafe.len() as u64
    );
    let pointer = guest.u64(output);
    assert_eq!(guest.wide(pointer, cafe.len()), cafe);
    assert!(pointer >= guest.dll_base && pointer < guest.dll_base + 0x4000);

    assert_eq!(guest.call("LoadStringA", [0, 18, output, 5]), 3);
    assert_eq!(guest.bytes(output, 4), b"Caf\0");
    assert_eq!(guest.call("LoadStringA", [0, 18, output, 6]), 5);
    assert_eq!(guest.bytes(output, 6), "Café\0".as_bytes());
    assert_eq!(guest.call("LoadStringW", [0, 17, output, 1]), 0);
    assert_eq!(guest.wide(output, 1), [0]);
    assert_eq!(guest.call("LoadStringA", [0, 18, output, 0]), 0);
    assert_eq!(guest.error(), 87);
    assert_eq!(guest.call("LoadStringW", [0, 18, 0xdead0000, 6]), 0);
    assert_eq!(guest.error(), 998);
}

#[test]
fn load_string_pointer_mode_refuses_writable_resource_mapping() {
    let mut exe = EXE.to_vec();
    // Original PE's second section is .rdata, at COFF section table +40.
    let characteristics = 0x188 + 40 + 36;
    exe[characteristics..characteristics + 4].copy_from_slice(&0xc0000040u32.to_le_bytes());
    let mut guest = Guest::new_with_exe(&exe);
    let output = DATA + 0x1000;
    guest.memory.write_u64(output, 0xdeadbeef).unwrap();
    assert_eq!(guest.call("LoadStringW", [0, 16, output, 0]), 0);
    assert_eq!(guest.error(), 50);
    assert_eq!(guest.u64(output), 0xdeadbeef);
    assert_eq!(guest.call("LoadStringW", [0, 16, output, 5]), 4);
    assert_eq!(
        guest.wide(output, 5),
        "EXE ".encode_utf16().chain([0]).collect::<Vec<_>>()
    );
}

#[test]
fn version_queries_return_binary_and_string_pointers_in_guest_buffer() {
    let mut guest = Guest::new();
    let name_a = DATA;
    let name_w = DATA + 0x100;
    let path_a = DATA + 0x200;
    let path_w = DATA + 0x400;
    let handle = DATA + 0x600;
    let pointer = DATA + 0x608;
    let length = DATA + 0x610;
    let block = DATA + 0x1000;
    guest.write_a(name_a, "resources.dll");
    guest.write_w(name_w, "resources.dll");
    guest.memory.write_u32(handle, u32::MAX).unwrap();
    let size = guest.call("GetFileVersionInfoSizeW", [name_w, handle, 0, 0]);
    assert!(size > 52 && size < 0x1000);
    assert_eq!(guest.memory.read_u32(handle).unwrap(), 0);
    assert_eq!(
        guest.call("GetFileVersionInfoSizeA", [name_a, 0, 0, 0]),
        size
    );
    guest
        .memory
        .write_bytes(block, &vec![0xcc; size as usize + 1])
        .unwrap();
    assert_eq!(
        guest.call("GetFileVersionInfoW", [name_w, u64::MAX, size, block]),
        1
    );
    assert_eq!(guest.bytes(block + size, 1), [0xcc]);
    guest.write_w(path_w, "\\");
    assert_eq!(
        guest.call("VerQueryValueW", [block, path_w, pointer, length]),
        1
    );
    let fixed = guest.u64(pointer);
    assert_eq!(guest.memory.read_u32(length).unwrap(), 52);
    assert!(fixed >= block && fixed + 52 <= block + size);
    assert_eq!(guest.memory.read_u32(fixed).unwrap(), 0xfeef04bd);
    assert_eq!(guest.memory.read_u32(fixed + 8).unwrap(), 0x00010002);
    assert_eq!(guest.memory.read_u32(fixed + 12).unwrap(), 0x00030004);
    assert_eq!(guest.memory.read_u32(fixed + 36).unwrap(), 2);

    guest.write_a(path_a, "\\VarFileInfo\\Translation");
    assert_eq!(
        guest.call("VerQueryValueA", [block, path_a, pointer, length]),
        1
    );
    assert_eq!(guest.memory.read_u32(length).unwrap(), 4);
    assert_eq!(guest.bytes(guest.u64(pointer), 4), [9, 4, 0xb0, 4]);

    let query = "\\StringFileInfo\\040904b0\\FileDescription";
    guest.write_w(path_w, query);
    guest.write_a(path_a, query);
    let expected = "Xenora DLL resource fixture";
    assert_eq!(
        guest.call("VerQueryValueW", [block, path_w, pointer, length]),
        1
    );
    let wide = guest.u64(pointer);
    let wide_units = expected.encode_utf16().chain([0]).collect::<Vec<_>>();
    assert_eq!(
        guest.memory.read_u32(length).unwrap() as usize,
        wide_units.len()
    );
    assert_eq!(guest.wide(wide, wide_units.len()), wide_units);
    assert_eq!(
        guest.call("VerQueryValueA", [block, path_a, pointer, length]),
        1
    );
    let narrow = guest.u64(pointer);
    assert_ne!(narrow, wide);
    assert!(narrow >= block && narrow + (expected.len() as u64) < block + size);
    assert_eq!(
        guest.memory.read_u32(length).unwrap() as usize,
        expected.len() + 1
    );
    assert_eq!(
        guest.bytes(narrow, expected.len() + 1),
        format!("{expected}\0").as_bytes()
    );
    guest.memory.write_bytes(narrow, b"!").unwrap();
    assert_eq!(
        guest.call("VerQueryValueA", [block, path_a, pointer, length]),
        0
    );
    assert_eq!(guest.error(), 13);

    guest.memory.write_u64(pointer, 0xdeadbeef).unwrap();
    assert_eq!(
        guest.call("VerQueryValueW", [block, path_w, pointer, 0xdead0000]),
        0
    );
    assert_eq!(guest.u64(pointer), 0xdeadbeef);
    assert_eq!(guest.error(), 998);
    guest.write_a(path_a, "\\StringFileInfo\\040904b0\\missing");
    assert_eq!(
        guest.call("VerQueryValueA", [block, path_a, pointer, length]),
        0
    );
    assert_eq!(guest.error(), 1812);
    // Still provisioned after module retirement; the file API does not need
    // the DLL to be loaded.
    assert!(
        guest
            .runtime
            .retire_image(guest.dll_base, &mut guest.memory)
    );
    assert_eq!(
        guest.call("GetFileVersionInfoSizeA", [name_a, 0, 0, 0]),
        size
    );
    guest.memory.write_bytes(block, &[0xcc; 8]).unwrap();
    assert_eq!(guest.call("GetFileVersionInfoA", [name_a, 0, 6, block]), 1);
    assert_eq!(guest.bytes(block + 6, 2), [0xcc; 2]);
    guest.write_a(name_a, "C:\\missing.dll");
    assert_eq!(guest.call("GetFileVersionInfoSizeA", [name_a, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 2);
}

#[test]
fn resource_enumeration_uses_real_guest_callbacks_and_retirement() {
    let mut guest = Guest::new();
    let context = DATA + 0x800;
    assert_eq!(
        guest.call_with_callbacks(
            "EnumResourceTypesW",
            [guest.dll_base, CALLBACK_TYPES, context, 0],
            5
        ),
        1
    );
    assert_eq!(guest.u64(context), 5);
    let name = guest.u64(context + 8);
    assert_eq!(
        guest.wide(name, 7),
        "CUSTOM".encode_utf16().chain([0]).collect::<Vec<_>>()
    );
    assert_eq!(guest.u64(context + 16), 6);
    assert_eq!(guest.u64(context + 24), 10);
    assert_eq!(guest.u64(context + 32), 16);
    assert_eq!(guest.u64(context + 40), 24);
    assert_eq!(guest.u64(context + 0x50), guest.dll_base);
    assert!(guest.memory.write_bytes(name, b"x").is_err());

    guest.memory.write_bytes(context, &[0; 0x80]).unwrap();
    assert_eq!(
        guest.call_with_callbacks(
            "EnumResourceTypesA",
            [guest.dll_base, CALLBACK_TYPES, context, 0],
            5
        ),
        1
    );
    assert_eq!(guest.bytes(guest.u64(context + 8), 7), b"CUSTOM\0");

    guest.memory.write_bytes(context, &[0; 0x80]).unwrap();
    assert_eq!(
        guest.call_with_callbacks(
            "EnumResourceNamesA",
            [guest.dll_base, 10, CALLBACK_NAMES, context],
            2
        ),
        1
    );
    assert_eq!(guest.u64(context), 2);
    assert_eq!(guest.bytes(guest.u64(context + 8), 5), b"BLOB\0");
    assert_eq!(guest.u64(context + 16), 101);
    assert_eq!(guest.u64(context + 0x50), 10);
    assert_eq!(guest.u64(context + 0x58), guest.dll_base);
    guest.memory.write_bytes(context, &[0; 0x80]).unwrap();
    guest.write_w(DATA, "CUSTOM");
    assert_eq!(
        guest.call_with_callbacks(
            "EnumResourceNamesW",
            [guest.dll_base, DATA, CALLBACK_NAMES, context],
            2
        ),
        1
    );
    assert_eq!(guest.u64(context), 2);
    let named = guest.u64(context + 8);
    assert_eq!(
        guest.wide(named, 7),
        "Résumé".encode_utf16().chain([0]).collect::<Vec<_>>()
    );
    assert_eq!(guest.u64(context + 16), 17);
    assert_eq!(guest.u64(context + 0x50), DATA);
    assert_eq!(
        guest.call_with_callbacks(
            "EnumResourceTypesW",
            [guest.dll_base, CALLBACK_STOP, context, 0],
            1
        ),
        0
    );
    assert_eq!(guest.error(), 15106);
    assert_eq!(
        guest.call(
            "EnumResourceNamesW",
            [guest.dll_base, 999, CALLBACK_NAMES, context]
        ),
        0
    );
    assert_eq!(guest.error(), 1813);

    let context64 = HIGH_CONTEXT + 0x100;
    assert_eq!(
        guest.call_with_fifth(
            "EnumResourceLanguagesW",
            [guest.dll_base, 10, 101, CALLBACK_LANGUAGES],
            context64,
            2,
        ),
        1
    );
    assert_eq!(guest.u64(context64), 2);
    assert_eq!(guest.u64(context64 + 8), 0x409);
    assert_eq!(guest.u64(context64 + 16), 0x40c);
    assert_eq!(guest.u64(context64 + 0x50), guest.dll_base);
    assert_eq!(guest.u64(context64 + 0x58), 10);
    assert_eq!(guest.u64(context64 + 0x60), 101);
    guest.memory.write_bytes(context64, &[0; 0x80]).unwrap();
    guest.write_a(DATA, "CUSTOM");
    guest.write_a(DATA + 0x100, "Résumé");
    assert_eq!(
        guest.call_with_fifth(
            "EnumResourceLanguagesA",
            [guest.dll_base, DATA, DATA + 0x100, CALLBACK_LANGUAGES],
            context64,
            2,
        ),
        1
    );
    assert_eq!(guest.u64(context64), 2);
    assert_eq!(guest.u64(context64 + 8), 0x409);
    assert_eq!(guest.u64(context64 + 16), 0x40c);
    assert_eq!(guest.u64(context64 + 0x58), DATA);
    assert_eq!(guest.u64(context64 + 0x60), DATA + 0x100);
    assert_eq!(
        guest.call_with_fifth(
            "EnumResourceLanguagesW",
            [guest.dll_base, 10, 101, CALLBACK_STOP],
            context64,
            1,
        ),
        0
    );
    assert_eq!(guest.error(), 15106);
    assert_eq!(
        guest.call_with_fifth(
            "EnumResourceLanguagesW",
            [guest.dll_base, 10, 102, CALLBACK_LANGUAGES],
            context64,
            0,
        ),
        0
    );
    assert_eq!(guest.error(), 1814);
    assert!(
        guest
            .runtime
            .retire_image(guest.dll_base, &mut guest.memory)
    );
    assert!(guest.memory.read_u16(named).is_err());
    assert_eq!(
        guest.call(
            "EnumResourceTypesW",
            [guest.dll_base, CALLBACK_TYPES, context, 0]
        ),
        0
    );
    assert_eq!(guest.error(), 6);
}

fn actctx(guest: &mut Guest, at: u64, flags: u32, source: u64, resource: u64, module: u64) {
    let mut bytes = [0u8; 56];
    bytes[0..4].copy_from_slice(&56u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&flags.to_le_bytes());
    bytes[8..16].copy_from_slice(&source.to_le_bytes());
    bytes[32..40].copy_from_slice(&resource.to_le_bytes());
    bytes[48..56].copy_from_slice(&module.to_le_bytes());
    guest.memory.write_bytes(at, &bytes).unwrap();
}

#[test]
fn activation_context_handles_references_and_thread_cookies() {
    let mut guest = Guest::new();
    let record = DATA + 0x100;
    let cookie = DATA + 0x200;
    let inner_cookie = DATA + 0x208;
    let current = DATA + 0x210;
    let dll_base = guest.dll_base;
    actctx(&mut guest, record, 0x8a, 0, 2, dll_base);
    guest.memory.write_u16(record + 18, 0x0411).unwrap();
    let h = guest.call("CreateActCtxW", [record, 0, 0, 0]);
    assert_ne!(h, u64::MAX);
    assert_ne!(h, 0);
    assert_eq!(guest.call("ActivateActCtx", [h, cookie, 0, 0]), 1);
    let outer = guest.u64(cookie);
    assert_ne!(outer, 0);
    assert_eq!(guest.call("GetCurrentActCtx", [current, 0, 0, 0]), 1);
    assert_eq!(guest.u64(current), h);
    guest.call("ReleaseActCtx", [h, 0, 0, 0]); // release GetCurrent reference
    guest.call("AddRefActCtx", [h, 0, 0, 0]);
    guest.call("ReleaseActCtx", [h, 0, 0, 0]);
    guest.teb = TEB2;
    assert_eq!(guest.call("GetCurrentActCtx", [current, 0, 0, 0]), 1);
    assert_eq!(guest.u64(current), 0);
    assert_eq!(guest.call("DeactivateActCtx", [0, outer, 0, 0]), 0);
    assert_eq!(guest.error(), 87);

    guest.teb = TEB;
    assert_eq!(guest.call("ActivateActCtx", [0, inner_cookie, 0, 0]), 1);
    assert_eq!(guest.call("GetCurrentActCtx", [current, 0, 0, 0]), 1);
    assert_eq!(guest.u64(current), 0);
    let inner = guest.u64(inner_cookie);
    assert_eq!(guest.call("DeactivateActCtx", [0, inner, 0, 0]), 1);
    assert_eq!(guest.call("GetCurrentActCtx", [current, 0, 0, 0]), 1);
    assert_eq!(guest.u64(current), h);
    guest.call("ReleaseActCtx", [h, 0, 0, 0]); // second GetCurrent
    guest.call("ReleaseActCtx", [h, 0, 0, 0]); // original handle
    assert_eq!(guest.call("DeactivateActCtx", [0, outer, 0, 0]), 1);
    assert_eq!(guest.call("ActivateActCtx", [h, cookie, 0, 0]), 0);
    assert_eq!(guest.error(), 6);

    actctx(&mut guest, record, 0x84, 0, 2, dll_base);
    assert_eq!(guest.call("CreateActCtxW", [record, 0, 0, 0]), u64::MAX);
    assert_eq!(guest.error(), 50);
    guest.write_a(DATA, "resources.exe");
    actctx(&mut guest, record, 8, DATA, 1, 0);
    let exe = guest.call("CreateActCtxA", [record, 0, 0, 0]);
    assert_ne!(exe, u64::MAX);
    assert_eq!(guest.call("ActivateActCtx", [exe, cookie, 0, 0]), 1);
    guest.call("ReleaseActCtx", [exe, 0, 0, 0]);
    guest.runtime.retire_thread(TEB);
    assert_eq!(guest.call("ActivateActCtx", [exe, cookie, 0, 0]), 0);
    assert_eq!(guest.error(), 6);
}

/// Unlike the in-memory call-site witness above, this package starts an
/// independently compiled PE entry point. The loader resolves the guest's
/// actual resource API imports and the sibling DLL's own exported function.
fn run_compiled_resource_package(
    executable: &[u8],
    library: &[u8],
) -> xenora_loader::PackageStartupResult {
    use xenora_loader::module_graph::PackageModule;
    use xenora_loader::module_layout::{ModuleImageDescriptor, ModuleLayoutPlan};
    use xenora_loader::{PackageStartupLayout, ParsedPe, run_package_startup};

    let runtime = Arc::new(ResourceRuntime::new());
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    runtime.register(&mut registry, &state);
    let package = [
        PackageModule {
            file_name: "resource-api.exe",
            bytes: executable,
        },
        PackageModule {
            file_name: "resource-api.dll",
            bytes: library,
        },
    ];
    let arena = ModuleLayoutArena {
        base: 0x1_a000_0000,
        size: 0x40000,
    };
    let descriptors: Vec<_> = package
        .iter()
        .map(|module| {
            ModuleImageDescriptor::from_parsed_pe(&ParsedPe::parse(module.bytes).unwrap())
        })
        .collect();
    let planned = ModuleLayoutPlan::build(arena, &[], &descriptors)
        .unwrap()
        .base_addresses()
        .unwrap();

    let mut store = ProvisionedModuleStore::new();
    for (index, module) in package.iter().enumerate() {
        store
            .insert(module.file_name, module.bytes, &registry)
            .unwrap();
        // Explicit hooks pending automatic loader admission in #2372.
        runtime
            .mount_image(
                planned[index],
                module.file_name,
                Arc::from(module.bytes),
                index == 0,
            )
            .unwrap();
    }
    state.set_provisioned_modules(store);

    let result = run_package_startup(
        &package,
        PackageStartupLayout {
            arena,
            stack_top: 0x2_0001_0000,
            thread_tls_base: 0x3_0000_0000,
        },
        0,
        registry,
        500_000,
        Some((Arc::clone(&state), 64)),
    )
    .expect("authored package maps, binds imports and runs");
    assert_eq!(result.diagnostics.unresolved_imports().count(), 0);
    assert_eq!(
        result
            .reservations
            .iter()
            .map(|module| module.base)
            .collect::<Vec<_>>(),
        planned,
    );
    for (index, image) in package.iter().enumerate() {
        assert_ne!(
            result.reservations[index].base,
            ParsedPe::parse(image.bytes).unwrap().image_base
        );
        assert_eq!(result.relocations[index].applied_dir64, 1);
    }
    assert!(result.dbt_metrics.native_bytes_emitted > 0);
    assert!(result.dbt_metrics.dbt_dispatches > 0);
    assert!(result.dbt_metrics.service_calls > 0);
    // The independently compiled C guest is allowed to exercise the
    // DBT's supported fallback boundary. The hand-authored ABI witnesses
    // above separately require zero fallbacks for every call.
    assert!(result.dbt_metrics.instructions_executed > result.dbt_metrics.interpreter_fallbacks);
    eprintln!(
        "compiled resource package DBT metrics: {:?}",
        result.dbt_metrics
    );
    result
}

#[test]
fn compiled_resource_guest_binds_real_pe_imports_and_calls_the_dll() {
    let executable = include_bytes!("../../../fixtures/pe/resources/api/resource-api.exe");
    let library = include_bytes!("../../../fixtures/pe/resources/api/resource-api.dll");
    let result = run_compiled_resource_package(executable, library);
    assert_eq!(
        result.execution.exit_reason,
        ExitReason::ProcessExit(0),
        "numbered checks in the source-authored resource API package"
    );
}

#[test]
fn compiled_resource_guest_detects_wrong_language_payload() {
    let executable = include_bytes!("../../../fixtures/pe/resources/api/resource-api.exe");
    let mut library =
        include_bytes!("../../../fixtures/pe/resources/api/resource-api.dll").to_vec();
    // The DLL contains the literal French RCDATA payload exactly once.
    // Mutating the final independent data byte must trigger the guest's
    // corresponding numbered check, not a loader/import refusal.
    let expected = b"DLL\0French\xfe";
    let offsets: Vec<_> = library
        .windows(expected.len())
        .enumerate()
        .filter_map(|(index, bytes)| (bytes == expected).then_some(index))
        .collect();
    assert_eq!(offsets.len(), 1);
    library[offsets[0] + expected.len() - 1] = 0xfd;
    let result = run_compiled_resource_package(executable, &library);
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(9));
}
