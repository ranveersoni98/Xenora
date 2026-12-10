// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed runtime services, called by translated guest code through a bound
//! import table, and the import parser and registry behind them.
//!
//! Expected values come from the public Win32, ISO C and Microsoft x64 calling
//! convention documentation, not from the registry or the handlers.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use xenora_loader::cpu::{CpuState, ExitReason, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::import_table::{ImportName, ImportTableError, MAX_IMPORTS, parse_imports};
use xenora_loader::imports::{
    IMPORT_TRAMPOLINE_BASE_VA, ImportError, ImportRegistry, RegistryError, ServiceStatus, Win64Args,
};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::ParsedPe;
use xenora_loader::probe::{ProbeConfig, ProbeReport, probe_pe_bytes};
use xenora_loader::runtime::{Call, Float32, Float64};
use xenora_loader::runtime_table::SERVICES;
use xenora_loader::services::{
    MAX_CAPTURED_OUTPUT, MAX_PROGRAM_ARGUMENT_BYTES, MockClock, ProgramArgumentsError,
    ServicesState, register_standard_services,
};

const BASE: u64 = 0x1_4000_0000;
const CODE_RVA: u32 = 0x1000;
const IDATA_RVA: u32 = 0x10000;
/// One 16-byte call stub per import: room for 2048 imports.
const CODE_LEN: usize = 0x8000;
const IDATA_RAW: usize = 0x200 + CODE_LEN;
const IDATA_LEN: usize = 0x40000;
const SCRATCH: u64 = 0x5_0000;
const CPBUF: u64 = 0x6_0000;
const STACK: u64 = 0x8_0000;
const STACK_TOP: u64 = STACK + 0x800;

#[derive(Clone)]
enum Symbol {
    Name(&'static str),
    Ordinal(u16),
}

/// Original PE32+ image importing `imports`. The code for import `n`, at RVA
/// 0x1000 + 16n, is `call [its slot]; hlt`.
struct Image {
    bytes: Vec<u8>,
    slots: Vec<u32>,
}

fn build(imports: &[(&str, Symbol)]) -> Image {
    build_image(imports, false)
}

/// The every-service witness uses one descriptor for each consecutive group
/// of imports from the same library, keeping the production descriptor limit
/// intact. Single-import descriptors remain available for malformed-table tests.
fn build_image(imports: &[(&str, Symbol)], group_by_module: bool) -> Image {
    assert!(
        16 * imports.len() <= CODE_LEN,
        "{} imports overflow the call-stub section",
        imports.len()
    );
    let mut pe = vec![0u8; IDATA_RAW + IDATA_LEN];
    fn put(pe: &mut [u8], at: usize, bytes: &[u8]) {
        pe[at..at + bytes.len()].copy_from_slice(bytes);
    }
    put(&mut pe, 0, b"MZ");
    put(&mut pe, 0x3C, &0x80u32.to_le_bytes());
    put(&mut pe, 0x80, b"PE\0\0");
    put(&mut pe, 0x84, &0x8664u16.to_le_bytes());
    put(&mut pe, 0x86, &2u16.to_le_bytes());
    put(&mut pe, 0x94, &240u16.to_le_bytes());
    let optional = 0x98;
    put(&mut pe, optional, &0x20Bu16.to_le_bytes());
    put(&mut pe, optional + 16, &CODE_RVA.to_le_bytes());
    put(&mut pe, optional + 24, &BASE.to_le_bytes());
    put(&mut pe, optional + 32, &0x1000u32.to_le_bytes());
    put(&mut pe, optional + 36, &0x200u32.to_le_bytes());
    put(
        &mut pe,
        optional + 56,
        &(IDATA_RVA + IDATA_LEN as u32).to_le_bytes(),
    );
    put(&mut pe, optional + 60, &0x200u32.to_le_bytes());
    put(&mut pe, optional + 108, &16u32.to_le_bytes());
    put(&mut pe, optional + 120, &IDATA_RVA.to_le_bytes());
    let groups: Vec<_> = if group_by_module {
        imports.chunk_by(|a, b| a.0 == b.0).collect()
    } else {
        imports.chunks(1).collect()
    };
    let descriptor_size = 20 * (groups.len() as u32 + 1);
    put(&mut pe, optional + 124, &descriptor_size.to_le_bytes());
    for (index, (name, rva, raw, len, flags)) in [
        (b".text", CODE_RVA, 0x200, CODE_LEN, 0x6000_0020u32),
        (b".idat", IDATA_RVA, IDATA_RAW, IDATA_LEN, 0xC000_0040),
    ]
    .into_iter()
    .enumerate()
    {
        let section = optional + 240 + 40 * index;
        put(&mut pe, section, name);
        put(&mut pe, section + 8, &(len as u32).to_le_bytes());
        put(&mut pe, section + 12, &rva.to_le_bytes());
        put(&mut pe, section + 16, &(len as u32).to_le_bytes());
        put(&mut pe, section + 20, &(raw as u32).to_le_bytes());
        put(&mut pe, section + 36, &flags.to_le_bytes());
    }

    let file = |rva: u32| IDATA_RAW + (rva - IDATA_RVA) as usize;
    let mut next = IDATA_RVA + descriptor_size;
    let mut take = |len: usize| {
        let rva = next;
        next = (next + len as u32 + 7) & !7;
        rva
    };
    let mut slots = Vec::new();
    for (descriptor_index, group) in groups.iter().enumerate() {
        let module = group[0].0;
        let module_rva = take(module.len() + 1);
        put(&mut pe, file(module_rva), module.as_bytes());
        let entries: Vec<u64> = group
            .iter()
            .map(|(_, symbol)| match symbol {
                Symbol::Ordinal(ordinal) => 1 << 63 | u64::from(*ordinal),
                Symbol::Name(name) => {
                    let hint = take(name.len() + 3);
                    put(&mut pe, file(hint) + 2, name.as_bytes());
                    u64::from(hint)
                }
            })
            .collect();
        let table_bytes = (group.len() + 1) * 8;
        let lookup = take(table_bytes);
        let iat = take(table_bytes);
        let descriptor = file(IDATA_RVA) + 20 * descriptor_index;
        put(&mut pe, descriptor, &lookup.to_le_bytes());
        put(&mut pe, descriptor + 12, &module_rva.to_le_bytes());
        put(&mut pe, descriptor + 16, &iat.to_le_bytes());
        for (offset, entry) in entries.into_iter().enumerate() {
            let entry_offset = 8 * offset as u32;
            let slot = iat + entry_offset;
            put(&mut pe, file(lookup + entry_offset), &entry.to_le_bytes());
            put(&mut pe, file(slot), &entry.to_le_bytes());
            let index = slots.len();
            slots.push(slot);

            let code_rva = CODE_RVA + 16 * index as u32;
            let displacement = slot.wrapping_sub(code_rva + 6);
            let at = 0x200 + 16 * index;
            put(&mut pe, at, &[0xFF, 0x15]); // call qword ptr [rip + displacement]
            put(&mut pe, at + 2, &displacement.to_le_bytes());
            put(&mut pe, at + 6, &[0xF4]); // hlt
        }
    }
    Image { bytes: pe, slots }
}

fn standard(clock: u64) -> (ImportRegistry, Arc<MockClock>) {
    let (registry, clock, _) = standard_with_state(clock);
    (registry, clock)
}

fn standard_with_state(clock: u64) -> (ImportRegistry, Arc<MockClock>, Arc<ServicesState>) {
    let clock = Arc::new(MockClock::new(clock));
    let state = Arc::new(ServicesState::new(clock.clone()));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state.clone());
    (registry, clock, state)
}

/// A guest whose image imports every generated service from its own library,
/// and `_errno` after them, which is registered by hand.
struct Guest {
    engine: DbtEngine,
    memory: GuestMemory,
    clock: Arc<MockClock>,
    state: Arc<ServicesState>,
    /// IAT slot RVAs in import order: the table services, `_errno`, then
    /// the legacy data symbols.
    slots: Vec<u32>,
    teb: u64,
    /// Upper halves and XMM lanes of unrelated arguments hold this pattern.
    xmm: [u128; 4],
}

impl Guest {
    fn new() -> Self {
        let mut imports: Vec<(&str, Symbol)> = SERVICES
            .iter()
            .map(|service| (service.library, Symbol::Name(service.symbol)))
            .collect();
        imports.push(("ucrtbase.dll", Symbol::Name("_errno")));
        for symbol in LEGACY_DATA_SYMBOLS {
            imports.push(("msvcrt.dll", Symbol::Name(symbol)));
        }
        for symbol in LEGACY_FUNCTION_SYMBOLS {
            imports.push(("msvcrt.dll", Symbol::Name(symbol)));
        }
        let image = build_image(&imports, true);
        let pe = ParsedPe::parse(&image.bytes).unwrap();
        let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
        memory
            .map_region(SCRATCH, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let (mut registry, clock, state) = standard_with_state(0x01DA_0000_1234_5678);
        let bound = registry
            .bind_imports(&pe, &image.bytes, BASE, &mut memory)
            .unwrap();
        assert_eq!(
            bound,
            SERVICES.len() + 1 + LEGACY_DATA_SYMBOLS.len() + LEGACY_FUNCTION_SYMBOLS.len()
        );
        let mut engine = DbtEngine::new(256 * 1024).unwrap();
        engine.set_import_registry(registry);
        Self {
            engine,
            memory,
            clock,
            state,
            slots: image.slots,
            teb: 0,
            xmm: [0xAAAA_BBBB_CCCC_DDDD_EEEE_FFFF_0123_4567; 4],
        }
    }

    fn run(&mut self, symbol: &str, args: &[u64]) -> (CpuState, ExitReason) {
        let index = SERVICES
            .iter()
            .position(|service| service.symbol == symbol)
            .or((symbol == "_errno").then_some(SERVICES.len()))
            .or(LEGACY_FUNCTION_SYMBOLS
                .iter()
                .position(|&entry| entry == symbol)
                .map(|index| SERVICES.len() + 1 + LEGACY_DATA_SYMBOLS.len() + index))
            .unwrap();
        let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA) + 16 * index as u64, STACK_TOP);
        cpu.gs_base = self.teb;
        for (index, register) in cpu.gpr.iter_mut().enumerate() {
            if index != Register::Rsp as usize {
                *register = 0x0101_0101_0101_0101 * (index as u64 + 1);
            }
        }
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, *value);
        }
        for (index, register) in cpu.xmm.iter_mut().enumerate() {
            *register = 0x1111_2222_3333_4444_5555_6666_7777_0000 + index as u128;
        }
        cpu.xmm[..4].copy_from_slice(&self.xmm);
        let before = cpu.clone();
        let result = self.engine.run(&mut cpu, &mut self.memory, 8);
        if result.exit_reason == ExitReason::Halt {
            use Register::{R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi, Rsp};
            for register in [Rbx, Rbp, Rdi, Rsi, Rsp, R12, R13, R14, R15] {
                assert_eq!(
                    cpu.get(register),
                    before.get(register),
                    "{symbol} {register:?}"
                );
            }
            assert_eq!(cpu.xmm[6..], before.xmm[6..], "{symbol}");
            assert_eq!(cpu.mxcsr, before.mxcsr, "{symbol}");
        }
        (cpu, result.exit_reason)
    }

    fn call(&mut self, symbol: &str, args: &[u64]) -> u64 {
        let (cpu, exit) = self.run(symbol, args);
        assert_eq!(exit, ExitReason::Halt, "{symbol}");
        cpu.get(Register::Rax)
    }

    fn last_error(&mut self) -> u64 {
        self.call("GetLastError", &[])
    }

    /// The calling thread's `errno`, read through the pointer `_errno` returns.
    fn errno(&mut self) -> u32 {
        let address = self.call("_errno", &[]);
        self.memory.read_u32(address).unwrap()
    }

    fn set_errno(&mut self, value: u32) {
        let address = self.call("_errno", &[]);
        self.memory.write_u32(address, value).unwrap();
    }
}

/// Bits above an `int` argument are not part of it.
const JUNK_HIGH: u64 = 0xFFFF_FFFF_0000_0000;

const PROCESS: u64 = u64::MAX;
const THREAD: u64 = u64::MAX - 1;

include!("runtime_services_parts/part01_identity_threads_time_udp_lasterror.rs");

/// Guest memory for format strings, argument lists and strings.
const TEXT: u64 = 0x100_0000;
const TEXT_LEN: usize = 0x10_0000 + 0x1000;
/// Where `print` puts the `va_list`, and where string arguments start.
const VA_LIST: u64 = TEXT + 0x400;
const STRINGS: u64 = TEXT + 0x800;
/// What a program built with mingw-w64 passes as the options of
/// `__stdio_common_vfprintf`.
const MINGW_OPTIONS: u64 = 0x24;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
const STDIO_EINVAL: u32 = 22;
/// The low 32 bits of an `int` result of -1, which is also `EOF`.
const STDIO_MINUS_ONE: u64 = 0xFFFF_FFFF;

/// A guest with its three standard streams and room for text.
fn stdio_guest() -> (Guest, [u64; 3]) {
    let mut guest = Guest::new();
    guest
        .memory
        .map_region(TEXT, TEXT_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    let streams = [0, 1, 2].map(|index| guest.call("__acrt_iob_func", &[index]));
    (guest, streams)
}

/// Put a NUL-terminated string in guest memory and return its address.
fn place(guest: &mut Guest, at: u64, text: &[u8]) -> u64 {
    guest.memory.write_bytes(at, text).unwrap();
    guest.memory.write_u8(at + text.len() as u64, 0).unwrap();
    at
}

/// Call `__stdio_common_vfprintf` as compiled code does: the format string
/// and the `va_list` are in guest memory, and the fifth argument is on the
/// stack above the shadow space.
fn print_with(
    guest: &mut Guest,
    options: u64,
    stream: u64,
    format: &[u8],
    slots: &[u64],
) -> (u64, ExitReason) {
    let format = place(guest, TEXT, format);
    for (index, slot) in slots.iter().enumerate() {
        guest
            .memory
            .write_u64(VA_LIST + 8 * index as u64, *slot)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
    let (cpu, exit) = guest.run("__stdio_common_vfprintf", &[options, stream, format, 0]);
    (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit)
}

fn print(guest: &mut Guest, stream: u64, format: &[u8], slots: &[u64]) -> u64 {
    let (count, exit) = print_with(guest, MINGW_OPTIONS, stream, format, slots);
    assert_eq!(
        exit,
        ExitReason::Halt,
        "{}",
        String::from_utf8_lossy(format)
    );
    count
}

/// The options of one `__stdio_common_vsprintf` family call, and what it
/// returned: the result and the exit. `count` is the third argument, and the
/// locale and the va_list pointer are the two stack slots, as the generated
/// code of mingw-w64 passes them.
fn buffer_print_with(
    guest: &mut Guest,
    symbol: &str,
    options: u64,
    buffer: u64,
    count: u64,
    format: &[u8],
    slots: &[u64],
) -> (u64, ExitReason) {
    let format = place(guest, TEXT, format);
    for (index, slot) in slots.iter().enumerate() {
        guest
            .memory
            .write_u64(VA_LIST + 8 * index as u64, *slot)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    guest.memory.write_u64(STACK_TOP + 40, VA_LIST).unwrap();
    let (cpu, exit) = guest.run(symbol, &[options, buffer, count, format]);
    (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit)
}

const STANDARD: u64 = MINGW_OPTIONS | 0x2;
const LEGACY: u64 = MINGW_OPTIONS | 0x1;

fn buffer_print(
    guest: &mut Guest,
    options: u64,
    buffer: u64,
    count: u64,
    format: &[u8],
    slots: &[u64],
) -> u64 {
    let (result, exit) = buffer_print_with(
        guest,
        "__stdio_common_vsprintf",
        options,
        buffer,
        count,
        format,
        slots,
    );
    assert_eq!(
        exit,
        ExitReason::Halt,
        "{}",
        String::from_utf8_lossy(format)
    );
    result
}

/// The bytes at `buffer` as the guest sees them, terminator included.
fn buffer_bytes(guest: &Guest, buffer: u64, count: usize) -> Vec<u8> {
    let mut bytes = vec![0xCC; count];
    guest.memory.read_bytes(buffer, &mut bytes).unwrap();
    bytes
}

/// A guest with the text region the buffer tests write to. The scratch
/// region is part of every guest.
fn buffer_guest() -> Guest {
    let mut guest = Guest::new();
    guest
        .memory
        .map_region(TEXT, TEXT_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    guest
}

include!("runtime_services_parts/part02_stdio_output_formatting.rs");

/// What mingw-w64's `sscanf`, `vsscanf`, `scanf` and `fscanf` pass as the
/// options of the scanf entry points: `_CRT_INTERNAL_SCANF_LEGACY_WIDE_SPECIFIERS`
/// (corecrt_stdio_config.h). `sscanf_s` and `scanf_s` pass
/// `_CRT_INTERNAL_SCANF_SECURECRT` alone.
const SCANF_OPTIONS: u64 = 0x2;
const SCANF_SECURE: u64 = 0x1;
/// Where the scanf tests let the guest's conversions assign.
const SCANNED: u64 = TEXT + 0x2000;
const SCANF_EOF: u64 = 0xFFFF_FFFF;

/// Call `__stdio_common_vsscanf` as compiled code does: the input and the
/// format in guest memory, the locale and the `va_list` pointer in the two
/// stack slots above the shadow space. The result's low half and the exit.
fn scan_string_with(
    guest: &mut Guest,
    options: u64,
    input: Option<&[u8]>,
    count: u64,
    format: &[u8],
    slots: &[u64],
) -> (u64, ExitReason) {
    let format = place(guest, TEXT, format);
    let input = input.map_or(0, |input| place(guest, STRINGS, input));
    for (index, slot) in slots.iter().enumerate() {
        guest
            .memory
            .write_u64(VA_LIST + 8 * index as u64, *slot)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    guest.memory.write_u64(STACK_TOP + 40, VA_LIST).unwrap();
    let (cpu, exit) = guest.run("__stdio_common_vsscanf", &[options, input, count, format]);
    (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit)
}

fn scan_string(guest: &mut Guest, input: &[u8], format: &[u8], slots: &[u64]) -> u64 {
    let (result, exit) =
        scan_string_with(guest, SCANF_OPTIONS, Some(input), u64::MAX, format, slots);
    assert_eq!(
        exit,
        ExitReason::Halt,
        "{}",
        String::from_utf8_lossy(format)
    );
    result
}

include!("runtime_services_parts/part03_sscanf_string.rs");

/// Call `__stdio_common_vfscanf` as compiled code does: the format in guest
/// memory, no locale, and the `va_list` pointer in the stack slot above the
/// shadow space. The result's low half and the exit.
fn scan_stream_with(
    guest: &mut Guest,
    options: u64,
    stream: u64,
    format: &[u8],
    slots: &[u64],
) -> (u64, ExitReason) {
    let format = place(guest, TEXT, format);
    for (index, slot) in slots.iter().enumerate() {
        guest
            .memory
            .write_u64(VA_LIST + 8 * index as u64, *slot)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
    let (cpu, exit) = guest.run("__stdio_common_vfscanf", &[options, stream, format, 0]);
    (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit)
}

fn scan_stream(guest: &mut Guest, stream: u64, format: &[u8], slots: &[u64]) -> u64 {
    let (result, exit) = scan_stream_with(guest, SCANF_OPTIONS, stream, format, slots);
    assert_eq!(
        exit,
        ExitReason::Halt,
        "{}",
        String::from_utf8_lossy(format)
    );
    result
}

/// `SCANNED` and the bytes after it.
fn scanned(guest: &Guest, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    guest.memory.read_bytes(SCANNED, &mut bytes).unwrap();
    bytes
}

include!("runtime_services_parts/part04_scanf_files_descriptors.rs");

include!("runtime_services_parts/part05_c_time_wide_output.rs");

const ENOENT: u32 = 2;
const EEXIST: u32 = 17;
const EBADF: u32 = 9;
const EMFILE: u32 = 24;
const ENOSPC: u32 = 28;
/// Where the file tests put a name, a mode and the buffer `fgets` fills.
const NAME: u64 = TEXT + 0x1000;
const MODE: u64 = TEXT + 0x1200;
const LINE: u64 = TEXT + 0x2000;
/// What the buffer holds before `fgets` is called.
const UNTOUCHED: u8 = 0xEE;

/// `fopen(name, mode)`, with both strings placed in guest memory.
fn open(guest: &mut Guest, name: &str, mode: &str) -> u64 {
    let name = place(guest, NAME, name.as_bytes());
    let mode = place(guest, MODE, mode.as_bytes());
    guest.call("fopen", &[name, mode])
}

/// `fopen` that must succeed.
fn opened(guest: &mut Guest, name: &str, mode: &str) -> u64 {
    let stream = open(guest, name, mode);
    assert_ne!(stream, 0, "fopen({name:?}, {mode:?})");
    stream
}

fn close(guest: &mut Guest, stream: u64) {
    assert_eq!(guest.call("fclose", &[stream]) & 0xFFFF_FFFF, 0);
}

/// Write `text` to a stream with `fwrite`, one item per byte.
fn write(guest: &mut Guest, stream: u64, text: &[u8]) {
    guest.memory.write_bytes(TEXT + 0x4000, text).unwrap();
    let count = text.len() as u64;
    assert_eq!(
        guest.call("fwrite", &[TEXT + 0x4000, 1, count, stream]),
        count
    );
}

/// Create or replace a file with exactly these bytes.
fn store(guest: &mut Guest, name: &str, bytes: &[u8]) {
    let stream = opened(guest, name, "wb");
    write(guest, stream, bytes);
    close(guest, stream);
}

/// `fgets(LINE, count, stream)`: the string it stored, or `None` for a null
/// result. Either way, the bytes it had no reason to write must be untouched.
fn line(guest: &mut Guest, stream: u64, count: u64) -> Option<Vec<u8>> {
    let room = (count as usize).min(0x400) + 16;
    guest
        .memory
        .write_bytes(LINE, &vec![UNTOUCHED; room])
        .unwrap();
    let result = guest.call("fgets", &[LINE, count, stream]);
    let mut after = vec![0; room];
    guest.memory.read_bytes(LINE, &mut after).unwrap();
    if result == 0 {
        assert!(
            after.iter().all(|byte| *byte == UNTOUCHED),
            "buffer written"
        );
        return None;
    }
    assert_eq!(result, LINE, "fgets returns its buffer");
    let end = after
        .iter()
        .position(|byte| *byte == 0)
        .expect("terminator");
    assert!(end < count as usize, "more than count - 1 characters");
    assert!(after[end + 1..].iter().all(|byte| *byte == UNTOUCHED));
    Some(after[..end].to_vec())
}

/// Every line of a file, read with `fgets` in the given mode.
fn lines(guest: &mut Guest, name: &str, mode: &str) -> Vec<Vec<u8>> {
    let stream = opened(guest, name, mode);
    let mut all = Vec::new();
    while let Some(text) = line(guest, stream, 96) {
        all.push(text);
        // A read that does not advance must fail, not loop for ever.
        assert!(all.len() <= 64, "{name}: fgets never reaches the end");
    }
    close(guest, stream);
    all
}

include!("runtime_services_parts/part06_file_streams.rs");

/// What a guest sees in `__argc` and `__argv`: the count, each argument's
/// bytes up to its terminator, and the pointer after the last argument.
fn guest_arguments(guest: &mut Guest) -> (u32, Vec<Vec<u8>>, u64) {
    let argc = guest.call("__p___argc", &[]);
    let argv = guest.call("__p___argv", &[]);
    let count = guest.memory.read_u32(argc).unwrap();
    let table = guest.memory.read_u64(argv).unwrap();
    let mut arguments = Vec::new();
    for index in 0..u64::from(count) {
        let mut at = guest.memory.read_u64(table + 8 * index).unwrap();
        let mut bytes = Vec::new();
        loop {
            match guest.memory.read_u8(at).unwrap() {
                0 => break,
                byte => bytes.push(byte),
            }
            at += 1;
        }
        arguments.push(bytes);
    }
    let after = guest.memory.read_u64(table + 8 * u64::from(count)).unwrap();
    (count, arguments, after)
}

include!("runtime_services_parts/part07_program_args_env_virtual_memory.rs");

fn call_rounding_service(
    registry: &ImportRegistry,
    symbol: &str,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    argument: u64,
) -> u64 {
    cpu.set(Register::Rcx, argument);
    let service = registry
        .resolve(
            "api-ms-win-crt-runtime-l1-1-0.dll",
            &ImportName::Name(symbol.into()),
        )
        .unwrap_or_else(|| panic!("api-ms-win-crt-runtime-l1-1-0.dll!{symbol}"));
    let args = Win64Args::new(cpu);
    (service.handler)(&args, cpu, memory).unwrap()
}

include!("runtime_services_parts/part08_rounding_wer_fp_memory.rs");

// The rest of math.h (#468). Expected values are not computed by the code
// under test: the exact functions' by hand from IEC 60559 (cross-checked with
// Python's `fractions`), the host functions' with mpmath 1.4.1 at 200 bits and
// rounded once to the nearest double or float.

/// Calls a math service with up to two float arguments and returns XMM0.
fn math_call(guest: &mut Guest, symbol: &str, arguments: &[u64], integers: &[u64]) -> u128 {
    let junk = 0xDEAD_BEEF_0BAD_F00D_u128 << 64;
    for (lane, bits) in guest.xmm.iter_mut().zip(arguments) {
        *lane = junk | u128::from(*bits);
    }
    let (cpu, exit) = guest.run(symbol, integers);
    assert_eq!(exit, ExitReason::Halt, "{symbol}");
    cpu.xmm[0]
}

fn math64(guest: &mut Guest, symbol: &str, arguments: &[f64]) -> u64 {
    let bits: Vec<u64> = arguments.iter().map(|x| x.to_bits()).collect();
    math_call(guest, symbol, &bits, &[0x4022_0000_0000_0000]) as u64
}

fn math32(guest: &mut Guest, symbol: &str, arguments: &[f32]) -> u32 {
    let bits: Vec<u64> = arguments
        .iter()
        .map(|x| u64::from(x.to_bits()) | 0xDEAD_0000_0000)
        .collect();
    math_call(guest, symbol, &bits, &[]) as u32
}

/// Distance in units in the last place between two doubles of the same sign.
fn ulps64(a: u64, b: u64) -> u64 {
    assert_eq!(a >> 63, b >> 63, "{a:#018X} {b:#018X}");
    a.abs_diff(b)
}

fn ulps32(a: u32, b: u32) -> u32 {
    assert_eq!(a >> 31, b >> 31, "{a:#010X} {b:#010X}");
    a.abs_diff(b)
}

include!("runtime_services_parts/part09_crt_math_exact_special.rs");

const CRT_MATH_API_SET: &str = "api-ms-win-crt-math-l1-1-0.dll";

fn crt_math_binary32_cpu(x: f32, y: f32, second_integer: u64) -> CpuState {
    let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA), STACK_TOP);
    cpu.set(Register::Rax, u64::MAX);
    cpu.set(Register::Rcx, JUNK_HIGH | u64::from(42.0_f32.to_bits()));
    cpu.set(Register::Rdx, second_integer);
    // Poison the rest of each lane to expose an accidental binary64 argument.
    let junk = 0xAAAA_BBBB_CCCC_DDDD_7FF8_0000_0000_0000_u128;
    cpu.xmm[0] = junk | u128::from(x.to_bits());
    cpu.xmm[1] = junk | u128::from(y.to_bits());
    cpu
}

include!("runtime_services_parts/part10_crt_math_binary32_abi.rs");

// --- registry ----------------------------------------------------------------

/// Bits above an `int` argument are not part of it.
/// The legacy CRT data imports the harness image carries after `_errno`,
/// in this order (#643).
const LEGACY_DATA_SYMBOLS: [&str; 7] = [
    "__argc",
    "__argv",
    "_environ",
    "__initenv",
    "_fmode",
    "_commode",
    "_timezone",
];

/// Legacy-linked binaries import these services from `msvcrt.dll`, where the
/// compatibility mapping resolves them to the same handlers as the modern
/// runtime.
const LEGACY_FUNCTION_SYMBOLS: [&str; 37] = [
    "__iob_func",
    "sscanf",
    "fprintf",
    "vfprintf",
    "strlen",
    "memcpy",
    "malloc",
    "free",
    "strcmp",
    "memchr",
    "strchr",
    "getenv",
    "sprintf",
    "_vsnprintf",
    "_vscprintf",
    "_time64",
    "_tzset",
    "_umask",
    "_getpid",
    "rand",
    "srand",
    "isalpha",
    "isdigit",
    "isalnum",
    "islower",
    "isupper",
    "isspace",
    "ispunct",
    "iscntrl",
    "isprint",
    "isgraph",
    "isxdigit",
    "isblank",
    "tolower",
    "toupper",
    "atoi",
    "atof",
];

const JUNK: u64 = 0xFFFF_FFFF_0000_0000;
/// The low 32 bits of an `int` result of -1.
const MINUS_ONE: u64 = 0xFFFF_FFFF;
const EINVAL: u32 = 22;

include!("runtime_services_parts/part11_crt_startup_legacy_env.rs");

fn named(name: &str) -> ImportName {
    ImportName::Name(name.to_owned())
}

include!("runtime_services_parts/part12_registry_metadata_conflicts.rs");

fn bind(registry: &mut ImportRegistry, image: &Image) -> (Result<usize, ImportError>, GuestMemory) {
    let pe = ParsedPe::parse(&image.bytes).unwrap();
    let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
    let result = registry.bind_imports(&pe, &image.bytes, BASE, &mut memory);
    (result, memory)
}

include!("runtime_services_parts/part13_binding_aliases_ordinals.rs");

/// Run the generated guest stub for import `slot` with one integer argument.
fn call_bound_slot(
    engine: &mut DbtEngine,
    memory: &mut GuestMemory,
    slot: usize,
    value: u64,
) -> u64 {
    let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA) + 16 * slot as u64, STACK_TOP);
    cpu.set(Register::Rcx, value);
    let result = engine.run(&mut cpu, memory, 1000);
    assert_eq!(result.exit_reason, ExitReason::Halt, "slot {slot}");
    cpu.get(Register::Rax)
}

include!("runtime_services_parts/part14_pointer_encoding.rs");

/// A registry with one service bound, and its trampoline address.
fn bound_service<F>(handler: F) -> (ImportRegistry, GuestMemory, u64)
where
    F: Fn(&Win64Args, &mut CpuState, &mut GuestMemory) -> Result<u64, ExitReason>
        + Send
        + Sync
        + 'static,
{
    let mut registry = ImportRegistry::new();
    registry.register("t.dll", "F", handler);
    let image = build(&[("t.dll", Symbol::Name("F"))]);
    let (result, mut memory) = bind(&mut registry, &image);
    assert_eq!(result, Ok(1));
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u64(STACK_TOP, 0x1234).unwrap();
    let trampoline = memory.read_u64(BASE + u64::from(image.slots[0])).unwrap();
    (registry, memory, trampoline)
}

include!("runtime_services_parts/part15_abi_preservation_calls.rs");

// --- import table --------------------------------------------------------------

fn inspect(image: &Image) -> ProbeReport {
    probe_pe_bytes(&image.bytes, &ProbeConfig::default()).unwrap()
}

/// File offset of an RVA in the import section.
fn file(rva: u32) -> usize {
    IDATA_RAW + (rva - IDATA_RVA) as usize
}

fn u32_at(image: &Image, at: usize) -> u32 {
    u32::from_le_bytes(image.bytes[at..at + 4].try_into().unwrap())
}

include!("runtime_services_parts/part16_import_table_inspection.rs");

/// The NUL-terminated string at `address` in guest memory.
fn guest_string(memory: &GuestMemory, address: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut at = address;
    loop {
        match memory.read_u8(at).unwrap() {
            0 => break,
            byte => bytes.push(byte),
        }
        at += 1;
    }
    bytes
}

/// A guest that imports one symbol from one module, so that the import table
/// a program built with mingw-w64 has can be bound and run.
fn aliased_guest(module: &'static str, symbol: &'static str) -> (DbtEngine, GuestMemory) {
    let image = build(&[(module, Symbol::Name(symbol))]);
    let pe = ParsedPe::parse(&image.bytes).unwrap();
    let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
    memory
        .map_region(SCRATCH, 0x100, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let (mut registry, _, _) = standard_with_state(0x01DA_0000_1234_5678);
    let bound = registry
        .bind_imports(&pe, &image.bytes, BASE, &mut memory)
        .unwrap();
    assert_eq!(bound, 1, "{module}!{symbol}");
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_import_registry(registry);
    (engine, memory)
}

include!("runtime_services_parts/part17_fputc_locale_stream_misc.rs");

/// Write the wide units of a string and return their address.
fn place_wide(guest: &mut Guest, at: u64, text: &str) -> u64 {
    let mut bytes = Vec::new();
    for unit in text.encode_utf16().chain([0]) {
        bytes.extend(unit.to_le_bytes());
    }
    guest.memory.write_bytes(at, &bytes).unwrap();
    at
}

include!("runtime_services_parts/part18_wide_buffer_formatting.rs");

/// Call a service whose arguments past the fourth ride the guest stack
/// above the shadow space, as compiled code passes them.
fn call6(guest: &mut Guest, symbol: &str, args: &[u64]) -> u64 {
    for (index, arg) in args.iter().enumerate().skip(4) {
        guest
            .memory
            .write_u64(STACK_TOP + 32 + 8 * (index - 4) as u64, *arg)
            .unwrap();
    }
    let registers = args.len().min(4);
    guest.call(symbol, &args[..registers])
}

include!("runtime_services_parts/part19_multibyte_wide_locale.rs");

/// Writes args 5 and 6 to the guest stack above the shadow space, then calls
/// with the first four in registers: the Microsoft x64 calling convention.

include!("runtime_services_parts/part20_string_compare_console_legacy.rs");

include!("runtime_services_parts/part21_legacy_files_pipes_osfhandle.rs");

include!("runtime_services_parts/part22_wide_files_com_narrow_locale.rs");

// Itanium C++ ABI guard variables (#934). A refused acquisition has no
// honest answer: compiler-generated callers read any nonzero result as
// permission to initialize, so the refusal stops the guest instead of
// answering.

include!("runtime_services_parts/part23_guard_xaudio2_waitpid.rs");
