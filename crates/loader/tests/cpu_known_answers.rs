// SPDX-License-Identifier: GPL-3.0-or-later

//! Architectural known answers for the guest CPU (issue #155).
//!
//! Expectations were derived from the Intel 64 and IA-32 Architectures Software
//! Developer's Manual, revision 093 (September 2026), not from Xenora. Encodings
//! were produced by Apple clang's x86-64 assembler and read back with `objdump`.
//! Nothing here was compared with x86 hardware. For MXCSR flags that the Intel text
//! states less directly, the AMD64 Architecture Programmer's Manual, Volume 1,
//! revision 3.23 (October 2020) was consulted as well, cited as "APM".
//!
//! Chronology: 700 table cases were written before any Xenora CPU source was
//! opened; one input and a few MXCSR fields were tightened later. The other cases
//! and the sweeps were written after the public interface and small parts of the
//! decoder and DBT had been seen, some of them after the first run. Review
//! follow-ups came after the source behind the first four defects had been read.
//! The author is the same AI model as the author of the code under test.
//!
//! Tests named `defect_*` state what the manual requires where the engines differ
//! today. They are ignored with a reason, so they never count as passed; run them
//! with `--ignored`.
//!
//! # Table format
//!
//! ```text
//! @ assembly text
//!   bytes of each instruction, `!` before the one expected to fault
//!   SDM volume and section
//! case_name: initial state => final state ! fault
//! ```
//!
//! Citations read "volume section": `1 4.8.4` is Volume 1, Section 4.8.4 and
//! `2B SHLD` is the SHLD entry of Volume 2B. All numbers are hexadecimal.
//!
//! * `rax=` and so on set a register. `x3=` sets an XMM register by lane, lane 0
//!   first: `b:`, `w:`, `d:`, `q:`, or only its low 32 (`s:`) or 64 (`r:`) bits.
//! * `m10=` is memory at `D+10`; `fs8=` and `gs8=` are relative to the segment
//!   bases. Bytes are in address order.
//! * `f=CpAz` lists status flags: upper case set, lower case clear. On the right
//!   a flag that is missing is undefined by the manual and is not compared;
//!   `f=*` and `keep=` require the initial value. A case without `f=` on the
//!   left runs with all flags clear and again with all flags set.
//! * `mx=` is MXCSR; `mx=~20:1b88` ignores the bits in `20`. `=?` ignores a value.
//! * `fcw=`, `fsw=` and `ftw=` are the x87 control, status and tag words. Every
//!   case starts with all three away from their FNINIT values.
//! * Symbols: `D` writable data, `U` the unmapped page after it, `R` read-only
//!   data, `S` stack, `C` code, `FSB` and `GSB` segment bases.
//! * Faults: `DE`, `GP`, `UD`, `XM`, and page faults `PFR`, `PFW`, `PFX` with
//!   their linear address. State must be as before the faulting instruction.
//!
//! Anything a case does not mention must keep its initial value.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, Mxcsr, RFlags, X87State};
use xenora_loader::dbt::{DbtEngine, is_native};
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};
use xenora_loader::x86_decode::decode;

const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const DATA_LEN: usize = 0x2000;
const UNMAPPED: u64 = DATA + DATA_LEN as u64;
const READ_ONLY: u64 = 0x52_0000;
const STACK_PAGE: u64 = 0x54_0000;
const STACK: u64 = STACK_PAGE + 0x800;
const FS_BASE: u64 = 0x60_0000;
const GS_BASE: u64 = 0x62_0000;
const PAGE: usize = 0x1000;

const CF: u8 = 1;
const PF: u8 = 2;
const AF: u8 = 4;
const ZF: u8 = 8;
const SF: u8 = 16;
const OF: u8 = 32;
const ALL_FLAGS: u8 = 63;

const REGISTERS: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];

// ---------------------------------------------------------------------------
// Case tables
// ---------------------------------------------------------------------------

include!("cpu_known_answers_parts/tables_alu.rs");
include!("cpu_known_answers_parts/tables_integer_memory.rs");
include!("cpu_known_answers_parts/tables_packed_fp.rs");
const GROUPS: &[(&str, &str)] = &[
    ("add_sub_flags", ADD_SUB_FLAGS),
    ("carry_chains", CARRY_CHAINS),
    ("logic", LOGIC),
    ("partial_registers", PARTIAL_REGISTERS),
    ("exchange", EXCHANGE),
    ("flag_moves", FLAG_MOVES),
    ("shift_rotate", SHIFT_ROTATE),
    ("multiply_divide", MULTIPLY_DIVIDE),
    ("bit_operations", BIT_OPERATIONS),
    ("conditions", CONDITIONS),
    ("stack_and_calls", STACK_AND_CALLS),
    ("strings", STRINGS),
    ("fs_gs", FS_GS),
    ("mov_moffs", MOV_MOFFS),
    ("decoding", DECODING),
    ("fences", FENCES),
    ("x87_init", X87_INIT),
    ("memory_faults", MEMORY_FAULTS),
    ("straddling_fault_address", STRADDLING_FAULT_ADDRESS),
    ("noncanonical_address", NONCANONICAL_ADDRESS),
    ("packed_integer_sse2", PACKED_INTEGER_SSE2),
    ("packed_integer_beyond_sse2", PACKED_INTEGER_BEYOND_SSE2),
    ("fp_rounding", FP_ROUNDING),
    ("fp_overflow_underflow", FP_OVERFLOW_UNDERFLOW),
    ("fp_ftz_daz_denormals", FP_FTZ_DAZ_DENORMALS),
    ("fp_nan_invalid_zero_divide", FP_NAN_INVALID_ZERO_DIVIDE),
    ("fp_min_max_compare", FP_MIN_MAX_COMPARE),
    ("fp_conversions", FP_CONVERSIONS),
    ("fp_packed_and_sticky", FP_PACKED_AND_STICKY),
    ("fp_mxcsr_and_unmasked", FP_MXCSR_AND_UNMASKED),
    ("fp_beyond_sse2", FP_BEYOND_SSE2),
    ("instruction_length", INSTRUCTION_LENGTH),
    ("exact_unmasked_overflow", EXACT_UNMASKED_OVERFLOW),
    ("page_crossing", PAGE_CROSSING),
];

/// Forms both engines refuse today, with the index of the refused instruction.
/// They are not verified, only required to be refused without changing state.
/// The 67H ModRM, LEA and 15-byte forms are no longer listed here: #1168
/// implements them, and their expected answers are verified by the ordinary
/// case sweep and by `cpu_addrsize.rs` in both engines. The string forms and
/// the ECX-count forms E0 through E3 stay refused honestly because their
/// narrow implicit registers are not modelled.
const UNSUPPORTED: &[(&str, usize)] = &[
    ("bt_memory_negative_offset", 0),
    ("bt_memory_positive_offset_beyond_operand", 0),
    ("bt_memory_register_offset_can_fault", 0),
    ("btr16_memory_negative_16bit_offset", 0),
    ("bts_memory_negative_offset", 0),
    ("enter_leave_round_trip", 0),
    ("movddup_movsldup_movshdup", 0),
    ("push16_moves_rsp_by_two", 0),
    ("operand_size_pushfq_is_refused", 0),
    ("operand_size_popfq_is_refused", 0),
    ("rep_movsb_addr32_uses_32bit_registers", 1),
];

// ---------------------------------------------------------------------------
// Table parsing
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Case {
    name: &'static str,
    asm: &'static str,
    cite: &'static str,
    code: Vec<u8>,
    /// Offset of each instruction in `code`.
    offsets: Vec<usize>,
    faulting: Option<usize>,
    input: &'static str,
    output: &'static str,
    fault: &'static str,
}

fn hex_bytes(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "odd hex {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex byte"))
        .collect()
}

/// Sum of hexadecimal numbers and symbols, such as `D+10` or `U-FSB`.
fn value(text: &str) -> u64 {
    let mut total = 0_u64;
    let mut rest = text;
    let mut negative = false;
    loop {
        let end = rest.find(['+', '-']).unwrap_or(rest.len());
        let term = match &rest[..end] {
            "D" => DATA,
            "U" => UNMAPPED,
            "R" => READ_ONLY,
            "S" => STACK,
            "C" => CODE,
            "FSB" => FS_BASE,
            "GSB" => GS_BASE,
            number => u64::from_str_radix(number, 16)
                .unwrap_or_else(|_| panic!("bad number {number} in {text}")),
        };
        total = if negative {
            total.wrapping_sub(term)
        } else {
            total.wrapping_add(term)
        };
        if end == rest.len() {
            return total;
        }
        negative = rest.as_bytes()[end] == b'-';
        rest = &rest[end + 1..];
    }
}

/// XMM value described by `text`, taking unnamed bits from `base`.
fn xmm_value(text: &str, base: u128) -> u128 {
    let (kind, lanes) = text.split_once(':').expect("xmm lane kind");
    let (bits, partial) = match kind {
        "b" => (8, false),
        "w" => (16, false),
        "d" => (32, false),
        "q" => (64, false),
        "s" => (32, true),
        "r" => (64, true),
        _ => panic!("xmm lane kind {kind}"),
    };
    let lanes: Vec<u128> = lanes
        .split(',')
        .map(|lane| u128::from_str_radix(lane, 16).expect("xmm lane"))
        .collect();
    if partial {
        assert_eq!(lanes.len(), 1, "{text}");
        let mask = (1_u128 << bits) - 1;
        return (base & !mask) | lanes[0];
    }
    assert_eq!(lanes.len() * bits, 128, "{text}");
    lanes
        .iter()
        .rev()
        .fold(0, |whole, lane| (whole << bits) | lane)
}

fn flag_bits(text: &str, upper: bool) -> u8 {
    text.chars()
        .filter(|letter| letter.is_ascii_uppercase() == upper)
        .fold(0, |bits, letter| {
            bits | match letter.to_ascii_uppercase() {
                'C' => CF,
                'P' => PF,
                'A' => AF,
                'Z' => ZF,
                'S' => SF,
                'O' => OF,
                _ => panic!("flag {letter}"),
            }
        })
}

fn parse(table: &'static str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut lines = table.lines().filter(|line| !line.is_empty());
    let (mut asm, mut cite) = ("", "");
    let (mut code, mut offsets, mut faulting) = (Vec::new(), Vec::new(), None);
    while let Some(line) = lines.next() {
        if let Some(text) = line.strip_prefix("@ ") {
            asm = text;
            (code, offsets, faulting) = (Vec::new(), Vec::new(), None);
            for (index, piece) in lines.next().expect("bytes").split_whitespace().enumerate() {
                let bytes = piece.strip_prefix('!').unwrap_or(piece);
                if bytes != piece {
                    faulting = Some(index);
                }
                offsets.push(code.len());
                code.extend(hex_bytes(bytes));
            }
            cite = lines.next().expect("citation").trim();
            assert!(cite.starts_with("SDM "), "{cite}");
            continue;
        }
        let (name, states) = line.split_once(':').expect("case name");
        let (input, rest) = states.split_once("=>").expect("case arrow");
        let (output, fault) = rest.split_once('!').unwrap_or((rest, ""));
        cases.push(Case {
            name,
            asm,
            cite,
            code: code.clone(),
            offsets: offsets.clone(),
            faulting,
            input: input.trim(),
            output: output.trim(),
            fault: fault.trim(),
        });
    }
    cases
}

// ---------------------------------------------------------------------------
// Guest state
// ---------------------------------------------------------------------------

fn pattern(address: u64) -> u8 {
    (address as u8).wrapping_mul(29).wrapping_add(0x47) ^ (address >> 8) as u8
}

fn region(base: u64, len: usize) -> Vec<u8> {
    (0..len as u64).map(|at| pattern(base + at)).collect()
}

/// Memory the cases can observe. Stack bytes below the initial stack pointer
/// are scratch and are not compared.
#[derive(Clone, PartialEq)]
struct Image {
    regions: BTreeMap<u64, Vec<u8>>,
}

impl Image {
    fn new() -> Self {
        let mut regions = BTreeMap::new();
        // Two separately mapped pages, so accesses can cross a mapping boundary.
        let second = DATA + PAGE as u64;
        for base in [DATA, second, READ_ONLY, STACK_PAGE, FS_BASE, GS_BASE] {
            regions.insert(base, region(base, PAGE));
        }
        Self { regions }
    }

    fn set(&mut self, address: u64, bytes: &[u8]) {
        for (address, byte) in (address..).zip(bytes) {
            let page = self.regions.get_mut(&(address & !0xfff));
            page.expect("mapped address")[address as usize & 0xfff] = *byte;
        }
    }

    fn load(&self, code: &[u8]) -> GuestMemory {
        let mut page = vec![0xcc; PAGE];
        page[..code.len()].copy_from_slice(code);
        page[code.len()] = 0xf4; // HLT ends the case.
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(CODE, PAGE, MemoryPermissions::READ_EXECUTE, &page)
            .expect("map code");
        for (&base, data) in &self.regions {
            let permissions = if base == READ_ONLY {
                MemoryPermissions::READ_ONLY
            } else {
                MemoryPermissions::READ_WRITE
            };
            memory
                .map_region_with_data(base, data.len(), permissions, data)
                .expect("map data");
        }
        memory
    }

    fn store(memory: &GuestMemory) -> Self {
        let mut image = Self::new();
        for (&base, data) in &mut image.regions {
            memory.read_bytes(base, data).expect("read back");
        }
        image
    }

    fn differences(&self, expected: &Self) -> String {
        let mut text = String::new();
        for (&base, data) in &self.regions {
            let first = if base == STACK_PAGE {
                (STACK - STACK_PAGE) as usize
            } else {
                0
            };
            let wanted = &expected.regions[&base];
            for at in first..data.len() {
                if data[at] != wanted[at] {
                    let address = base + at as u64;
                    let _ = write!(
                        text,
                        " [{address:x}]={:02x} want {:02x}",
                        data[at], wanted[at]
                    );
                }
            }
        }
        text
    }
}

fn initial_cpu() -> CpuState {
    let mut cpu = CpuState::new(CODE, STACK);
    for (index, register) in cpu.gpr.iter_mut().enumerate() {
        if index != 4 {
            *register = 0xa55a_c33c_9669_0000 | (index as u64 * 0x0101 + 0x9020);
        }
    }
    for (index, register) in cpu.xmm.iter_mut().enumerate() {
        *register = 0x5aa5_3cc3_6996_f00f_7ee7_1881_2442_0000 | (index as u128 * 0x0111 + 0x0203);
    }
    cpu.fs_base = FS_BASE;
    cpu.gs_base = GS_BASE;
    // None of the three is what FNINIT sets, so a reset is always visible and
    // an instruction that wrongly resets one is caught by any case.
    cpu.x87 = X87State {
        control: 0x0c40,
        status: 0x2b05,
        tag: 0x5a5a,
    };
    cpu
}

fn set_flags(flags: &mut RFlags, bits: u8) {
    flags.cf = bits & CF != 0;
    flags.pf = bits & PF != 0;
    flags.af = bits & AF != 0;
    flags.zf = bits & ZF != 0;
    flags.sf = bits & SF != 0;
    flags.of = bits & OF != 0;
}

fn get_flags(flags: &RFlags) -> u8 {
    u8::from(flags.cf)
        | u8::from(flags.pf) << 1
        | u8::from(flags.af) << 2
        | u8::from(flags.zf) << 3
        | u8::from(flags.sf) << 4
        | u8::from(flags.of) << 5
}

fn show_flags(bits: u8, mask: u8) -> String {
    "CPAZSO"
        .chars()
        .enumerate()
        .map(|(at, letter)| match (mask >> at & 1, bits >> at & 1) {
            (0, _) => '-',
            (_, 0) => letter.to_ascii_lowercase(),
            _ => letter,
        })
        .collect()
}

/// Final state a case requires, with the parts it leaves open.
struct Expected {
    cpu: CpuState,
    image: Image,
    flag_mask: u8,
    mxcsr_mask: u32,
    open_gpr: u16,
    open_xmm: u16,
}

/// Apply `text` to a state. `open` collects the parts marked `=?`.
fn apply(text: &str, expected: &mut Expected) {
    for token in text.split_whitespace() {
        let (key, data) = token.split_once('=').expect("key=value");
        if matches!(key, "f" | "keep") {
            continue;
        }
        if let Some(index) = REGISTERS.iter().position(|name| *name == key) {
            if data == "?" {
                expected.open_gpr |= 1 << index;
            } else {
                expected.cpu.gpr[index] = value(data);
            }
        } else if key == "rip" {
            expected.cpu.rip = value(data);
        } else if key == "gsbase" {
            expected.cpu.gs_base = value(data);
        } else if let Some(word) = match key {
            "fcw" => Some(&mut expected.cpu.x87.control),
            "fsw" => Some(&mut expected.cpu.x87.status),
            "ftw" => Some(&mut expected.cpu.x87.tag),
            _ => None,
        } {
            *word = u16::try_from(value(data)).expect("a 16-bit x87 word");
        } else if key == "mx" {
            if data == "?" {
                expected.mxcsr_mask = 0;
            } else if let Some(masked) = data.strip_prefix('~') {
                let (ignored, bits) = masked.split_once(':').expect("mask:value");
                expected.mxcsr_mask = !(value(ignored) as u32);
                expected.cpu.mxcsr = Mxcsr(value(bits) as u32);
            } else {
                expected.cpu.mxcsr = Mxcsr(value(data) as u32);
            }
        } else if let Some(index) = key.strip_prefix('x') {
            let index: usize = index.parse().expect("xmm index");
            if data == "?" {
                expected.open_xmm |= 1 << index;
            } else {
                expected.cpu.xmm[index] = xmm_value(data, expected.cpu.xmm[index]);
            }
        } else {
            let (base, offset) = if let Some(offset) = key.strip_prefix("fs") {
                (FS_BASE, offset)
            } else if let Some(offset) = key.strip_prefix("gs") {
                (GS_BASE, offset)
            } else {
                (DATA, key.strip_prefix('m').expect("known key"))
            };
            expected.image.set(base + value(offset), &hex_bytes(data));
        }
    }
}

fn initial_state(case: &Case) -> Expected {
    let mut start = Expected {
        cpu: initial_cpu(),
        image: Image::new(),
        flag_mask: 0,
        mxcsr_mask: !0,
        open_gpr: 0,
        open_xmm: 0,
    };
    apply(case.input, &mut start);
    start
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.split_whitespace()
        .find_map(|token| token.strip_prefix(key)?.strip_prefix('='))
}

// ---------------------------------------------------------------------------
// Engines
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Interpreter,
    Dbt,
    /// The second run of a block the engine already translated.
    DbtCached,
    /// One instruction per dispatch, so every block is cut short.
    DbtStepped,
}

const ENGINES: [Engine; 4] = [
    Engine::Interpreter,
    Engine::Dbt,
    Engine::DbtCached,
    Engine::DbtStepped,
];
const BUDGET: usize = 1000;
const JIT_CAPACITY: usize = 64 * 1024;

fn new_dbt() -> DbtEngine {
    DbtEngine::new(JIT_CAPACITY).expect("JIT memory")
}

fn run(engine: Engine, cpu: &CpuState, memory: &mut GuestMemory) -> (CpuState, ExitReason) {
    match engine {
        Engine::Interpreter => {
            let result = Interpreter::new(cpu.clone(), memory, BUDGET).run();
            (result.final_state, result.exit_reason)
        }
        Engine::Dbt => run_dbt(&mut new_dbt(), cpu, memory, BUDGET),
        Engine::DbtCached => {
            let mut dbt = new_dbt();
            let mut scratch = memory.clone();
            run_dbt(&mut dbt, cpu, &mut scratch, BUDGET);
            let warm = dbt.metrics;
            let result = run_dbt(&mut dbt, cpu, memory, BUDGET);
            // Nothing is cached when the first instruction does not decode.
            assert!(
                warm.blocks_compiled == 0 || dbt.metrics.cache_hits > warm.cache_hits,
                "second run missed the cache: {warm:?} then {:?}",
                dbt.metrics
            );
            assert_eq!(dbt.metrics.blocks_compiled, warm.blocks_compiled);
            result
        }
        Engine::DbtStepped => {
            let mut dbt = new_dbt();
            let mut state = cpu.clone();
            for _ in 0..BUDGET {
                let (next, exit) = run_dbt(&mut dbt, &state, memory, 1);
                if exit != ExitReason::StepLimitExceeded {
                    return (next, exit);
                }
                state = next;
            }
            (state, ExitReason::StepLimitExceeded)
        }
    }
}

fn run_dbt(
    dbt: &mut DbtEngine,
    cpu: &CpuState,
    memory: &mut GuestMemory,
    budget: usize,
) -> (CpuState, ExitReason) {
    let mut state = cpu.clone();
    let result = dbt.run(&mut state, memory, budget);
    assert_eq!(state, result.final_state, "DBT reported two final states");
    (result.final_state, result.exit_reason)
}

fn fault_matches(expected: &str, exit: &ExitReason) -> bool {
    let mut words = expected.split_whitespace();
    let kind = words.next().expect("fault kind");
    let address = words.next().map(value);
    match (kind, exit) {
        ("DE", ExitReason::DivideError)
        | ("GP", ExitReason::GeneralProtection)
        | ("UD", ExitReason::IllegalInstruction(_))
        | ("XM", ExitReason::SimdException) => true,
        ("PFR" | "PFW" | "PFX", ExitReason::MemoryFault(MemoryError::UnmappedAddress(at))) => {
            Some(*at) == address
        }
        (
            kind,
            ExitReason::MemoryFault(MemoryError::PermissionViolation {
                address: at,
                required,
            }),
        ) => {
            let access = match kind {
                "PFR" => "read",
                "PFW" => "write",
                "PFX" => "execute",
                _ => return false,
            };
            Some(*at) == address && *required == access
        }
        _ => false,
    }
}

/// Every way the case differs from its known answer.
fn check(case: &Case, engine: Engine, initial_flags: u8) -> Result<(), String> {
    let mut start = initial_state(case);
    set_flags(&mut start.cpu.flags, initial_flags);
    let mut memory = start.image.load(&case.code);

    let mut want = Expected {
        cpu: start.cpu.clone(),
        image: start.image.clone(),
        ..start
    };
    let faulting = case.faulting.map(|index| case.offsets[index]);
    want.cpu.rip = CODE + faulting.unwrap_or(case.code.len() + 1) as u64;
    apply(case.output, &mut want);
    let mut flags = initial_flags;
    want.flag_mask = match field(case.output, "f") {
        Some("*") => ALL_FLAGS,
        Some(text) => {
            let (set, clear) = (flag_bits(text, true), flag_bits(text, false));
            flags = (flags | set) & !clear;
            set | clear | field(case.output, "keep").map_or(0, |kept| flag_bits(kept, true))
        }
        None if !case.fault.is_empty() => ALL_FLAGS,
        None => 0,
    };

    let (cpu, exit) = run(engine, &start.cpu, &mut memory);
    let mut text = String::new();
    let expected_exit = if case.fault.is_empty() {
        exit == ExitReason::Halt
    } else {
        fault_matches(case.fault, &exit)
    };
    if !expected_exit {
        let wanted = if case.fault.is_empty() {
            "Halt"
        } else {
            case.fault
        };
        let _ = write!(text, " exit {exit:?} want {wanted};");
    }
    for (index, name) in REGISTERS.iter().enumerate() {
        if want.open_gpr >> index & 1 == 0 && cpu.gpr[index] != want.cpu.gpr[index] {
            let _ = write!(
                text,
                " {name}={:016x} want {:016x};",
                cpu.gpr[index], want.cpu.gpr[index]
            );
        }
        if want.open_xmm >> index & 1 == 0 && cpu.xmm[index] != want.cpu.xmm[index] {
            let _ = write!(
                text,
                " xmm{index}={:032x} want {:032x};",
                cpu.xmm[index], want.cpu.xmm[index]
            );
        }
    }
    if cpu.rip != want.cpu.rip {
        let _ = write!(text, " rip={:x} want {:x};", cpu.rip, want.cpu.rip);
    }
    let got_flags = get_flags(&cpu.flags);
    if (got_flags ^ flags) & want.flag_mask != 0 {
        let _ = write!(
            text,
            " flags={} want {};",
            show_flags(got_flags, want.flag_mask),
            show_flags(flags, want.flag_mask)
        );
    }
    if (cpu.mxcsr.0 ^ want.cpu.mxcsr.0) & want.mxcsr_mask != 0 {
        let _ = write!(
            text,
            " mxcsr={:x} want {:x} under {:x};",
            cpu.mxcsr.0, want.cpu.mxcsr.0, want.mxcsr_mask
        );
    }
    if (cpu.fs_base, cpu.gs_base) != (want.cpu.fs_base, want.cpu.gs_base) {
        text.push_str(" segment base changed;");
    }
    if cpu.x87 != want.cpu.x87 {
        let _ = write!(text, " x87={:04x?} want {:04x?};", cpu.x87, want.cpu.x87);
    }
    let memory_text = Image::store(&memory).differences(&want.image);
    if !memory_text.is_empty() {
        let _ = write!(text, " memory{memory_text};");
    }
    if text.is_empty() { Ok(()) } else { Err(text) }
}

fn flag_sweep(case: &Case) -> Vec<u8> {
    match field(case.input, "f") {
        Some(text) => vec![flag_bits(text, true)],
        None => vec![0, ALL_FLAGS],
    }
}

/// Failures of one case, with engines that fail the same way on one line.
fn failures(case: &Case) -> Vec<String> {
    let mut seen: Vec<(String, Vec<String>)> = Vec::new();
    for flags in flag_sweep(case) {
        for engine in ENGINES {
            if let Err(text) = check(case, engine, flags) {
                let who = format!("{engine:?}/{}", show_flags(flags, ALL_FLAGS));
                match seen.iter_mut().find(|(known, _)| *known == text) {
                    Some((_, engines)) => engines.push(who),
                    None => seen.push((text, vec![who])),
                }
            }
        }
    }
    seen.into_iter()
        .map(|(text, engines)| {
            format!(
                "{} [{}] ({})\n    {}:{text}",
                case.name,
                case.asm,
                case.cite,
                engines.join(", ")
            )
        })
        .collect()
}

fn check_group(table: &'static str) {
    let cases = parse(table);
    let mut report = Vec::new();
    let mut verified = 0;
    for case in cases.iter().filter(|case| refused_at(case.name).is_none()) {
        let found = failures(case);
        if found.is_empty() {
            verified += 1;
        }
        report.extend(found);
    }
    println!("{verified} known answers verified of {}", cases.len());
    assert!(
        report.is_empty(),
        "{} of {} cases disagree with the manual:\n{}",
        report.len(),
        cases.len(),
        report.join("\n")
    );
}

#[test]
fn add_sub_flags() {
    check_group(ADD_SUB_FLAGS);
}

#[test]
fn carry_chains() {
    check_group(CARRY_CHAINS);
}

#[test]
fn logic() {
    check_group(LOGIC);
}

#[test]
fn partial_registers() {
    check_group(PARTIAL_REGISTERS);
}

#[test]
fn exchange() {
    check_group(EXCHANGE);
}

#[test]
fn immediate_stores() {
    check_group(IMMEDIATE_STORES);
}

#[test]
fn flag_moves() {
    check_group(FLAG_MOVES);
}

#[test]
fn shift_rotate() {
    check_group(SHIFT_ROTATE);
}

#[test]
fn multiply_divide() {
    check_group(MULTIPLY_DIVIDE);
}

#[test]
fn bit_operations() {
    check_group(BIT_OPERATIONS);
}

#[test]
fn conditions() {
    check_group(CONDITIONS);
}

#[test]
fn stack_and_calls() {
    check_group(STACK_AND_CALLS);
}

#[test]
fn strings() {
    check_group(STRINGS);
}

#[test]
fn fs_gs() {
    check_group(FS_GS);
}

#[test]
fn mov_moffs() {
    check_group(MOV_MOFFS);
}

#[test]
fn decoding() {
    check_group(DECODING);
}

#[test]
fn fences() {
    check_group(FENCES);
}

#[test]
fn x87_init() {
    check_group(X87_INIT);
}

#[test]
fn memory_faults() {
    check_group(MEMORY_FAULTS);
}

#[test]
fn straddling_fault_address() {
    check_group(STRADDLING_FAULT_ADDRESS);
}

#[test]
fn noncanonical_address() {
    check_group(NONCANONICAL_ADDRESS);
}

#[test]
fn packed_integer_sse2() {
    check_group(PACKED_INTEGER_SSE2);
}

#[test]
fn packed_integer_beyond_sse2() {
    check_group(PACKED_INTEGER_BEYOND_SSE2);
}

#[test]
fn fp_rounding() {
    check_group(FP_ROUNDING);
}

#[test]
fn fp_overflow_underflow() {
    check_group(FP_OVERFLOW_UNDERFLOW);
}

#[test]
fn fp_ftz_daz_denormals() {
    check_group(FP_FTZ_DAZ_DENORMALS);
}

#[test]
fn fp_nan_invalid_zero_divide() {
    check_group(FP_NAN_INVALID_ZERO_DIVIDE);
}

#[test]
fn fp_min_max_compare() {
    check_group(FP_MIN_MAX_COMPARE);
}

#[test]
fn fp_conversions() {
    check_group(FP_CONVERSIONS);
}

#[test]
fn fp_packed_and_sticky() {
    check_group(FP_PACKED_AND_STICKY);
}

#[test]
fn fp_mxcsr_and_unmasked() {
    check_group(FP_MXCSR_AND_UNMASKED);
}

#[test]
fn fp_beyond_sse2() {
    check_group(FP_BEYOND_SSE2);
}

#[test]
fn instruction_length() {
    check_group(INSTRUCTION_LENGTH);
}

#[test]
fn exact_unmasked_overflow() {
    check_group(EXACT_UNMASKED_OVERFLOW);
}

#[test]
fn page_crossing() {
    check_group(PAGE_CROSSING);
}

fn all_cases() -> Vec<(&'static str, Case)> {
    GROUPS
        .iter()
        .flat_map(|(group, table)| parse(table).into_iter().map(move |case| (*group, case)))
        .collect()
}

#[test]
fn case_names_are_unique_and_listed_exceptions_exist() {
    let cases = all_cases();
    let names: BTreeSet<&str> = cases.iter().map(|(_, case)| case.name).collect();
    assert_eq!(names.len(), cases.len(), "duplicate case name");
    for (name, _) in UNSUPPORTED {
        assert!(names.contains(name), "unknown case {name}");
    }
}

/// The instruction index at which both engines refuse a case, if they do.
fn refused_at(name: &str) -> Option<usize> {
    let entry = UNSUPPORTED.iter().find(|(known, _)| *known == name)?;
    Some(entry.1)
}

/// A form outside the supported set must be refused at that instruction, never
/// approximated. The state must be exactly what the instructions before it left:
/// the reference is an interpreter run of only those instructions, and their
/// own results are checked by other cases.
#[test]
fn unsupported_forms_are_refused_without_changing_state() {
    for (_, case) in all_cases() {
        let Some(index) = refused_at(case.name) else {
            continue;
        };
        let offset = case.offsets[index];
        for flags in flag_sweep(&case) {
            let mut start = initial_state(&case);
            set_flags(&mut start.cpu.flags, flags);
            let mut before = start.image.load(&case.code[..offset]);
            let (mut wanted, exit) = run(Engine::Interpreter, &start.cpu, &mut before);
            assert_eq!(exit, ExitReason::Halt, "{} prefix", case.name);
            wanted.rip = CODE + offset as u64;
            for engine in ENGINES {
                let mut memory = start.image.load(&case.code);
                let (cpu, exit) = run(engine, &start.cpu, &mut memory);
                let what = format!("{} on {engine:?}", case.name);
                assert!(
                    matches!(exit, ExitReason::IllegalInstruction(_)),
                    "{what}: {exit:?}"
                );
                assert_eq!(cpu, wanted, "{what}");
                // Scratch stack included: a refused push must not write it.
                let (got, wanted) = (Image::store(&memory), Image::store(&before));
                assert!(got == wanted, "{what}: memory changed");
            }
        }
    }
}

/// Which route each verified instruction takes in the DBT. The per-instruction
/// answer of `is_native` must agree with the engine's own fallback counter for
/// every straight-line case that does not fault; for the others the route is only
/// what `is_native` predicts. Run with `--nocapture` for the list.
#[test]
fn dbt_route_of_every_case_is_recorded() {
    let mut native: BTreeSet<&str> = BTreeSet::new();
    let mut helper: BTreeSet<&str> = BTreeSet::new();
    let mut counts: BTreeMap<&str, [usize; 3]> = BTreeMap::new();
    let (mut counted, mut predicted) = (0, 0);
    for (group, case) in all_cases() {
        if refused_at(case.name).is_some() {
            continue;
        }
        let start = initial_state(&case);
        let memory = start.image.load(&case.code);
        let text: Vec<&str> = case.asm.split(';').map(str::trim).collect();
        let mut routes = Vec::new();
        let mut repeats = false;
        for (index, &offset) in case.offsets.iter().enumerate() {
            let Ok(insn) = decode(CODE + offset as u64, |at| memory.fetch_instruction_byte(at))
            else {
                continue;
            };
            let name = text.get(index).copied().unwrap_or(case.asm);
            routes.push(is_native(&insn));
            repeats |= insn.rep;
            if is_native(&insn) {
                native.insert(name);
            } else {
                helper.insert(name);
            }
        }
        let kind = match (routes.contains(&true), routes.contains(&false)) {
            (true, false) => 0,
            (false, true) => 1,
            (true, true) => 2,
            (false, false) => continue,
        };
        counts.entry(group).or_default()[kind] += 1;
        // Straight-line cases run each instruction once, so the counter must equal
        // the number of helper instructions. A REP form runs once per element.
        let labelled = text.iter().any(|piece| {
            piece
                .split_once(':')
                .is_some_and(|(label, _)| label.parse::<u8>().is_ok())
        });
        if !labelled && !repeats && case.fault.is_empty() && routes.len() == case.offsets.len() {
            let mut dbt = new_dbt();
            let mut memory = memory.clone();
            run_dbt(&mut dbt, &start.cpu, &mut memory, BUDGET);
            assert_eq!(
                dbt.metrics.interpreter_fallbacks,
                routes.iter().filter(|native| !**native).count(),
                "{}: {:?}",
                case.name,
                dbt.metrics
            );
            counted += 1;
        } else {
            predicted += 1;
        }
    }
    println!(
        "{counted} cases confirmed by the fallback counter; {predicted} cases with branches or \
         faults are only predicted by is_native"
    );
    println!("group: cases with only native code / only helpers / both");
    for (group, [only_native, only_helper, both]) in counts {
        println!("{group}: {only_native} / {only_helper} / {both}");
    }
    println!("native instructions:");
    native.iter().for_each(|name| println!("  {name}"));
    println!("helper instructions:");
    helper.iter().for_each(|name| println!("  {name}"));
}

// ---------------------------------------------------------------------------
// Sweeps computed from the manual's definitions
// ---------------------------------------------------------------------------

/// Operands are AL/AX/EAX/RAX and BL/BX/EBX/RBX; shift counts are in CL.
const BINARY: &[(&str, [&str; 4])] = &[
    ("add", ["00d8", "6601d8", "01d8", "4801d8"]),
    ("adc", ["10d8", "6611d8", "11d8", "4811d8"]),
    ("sub", ["28d8", "6629d8", "29d8", "4829d8"]),
    ("sbb", ["18d8", "6619d8", "19d8", "4819d8"]),
    ("cmp", ["38d8", "6639d8", "39d8", "4839d8"]),
    ("and", ["20d8", "6621d8", "21d8", "4821d8"]),
    ("or", ["08d8", "6609d8", "09d8", "4809d8"]),
    ("xor", ["30d8", "6631d8", "31d8", "4831d8"]),
    ("test", ["84d8", "6685d8", "85d8", "4885d8"]),
];
const UNARY: &[(&str, [&str; 4])] = &[
    ("inc", ["fec0", "66ffc0", "ffc0", "48ffc0"]),
    ("dec", ["fec8", "66ffc8", "ffc8", "48ffc8"]),
    ("neg", ["f6d8", "66f7d8", "f7d8", "48f7d8"]),
    ("not", ["f6d0", "66f7d0", "f7d0", "48f7d0"]),
];
const SHIFTS: &[(&str, [&str; 4])] = &[
    ("rol", ["d2c0", "66d3c0", "d3c0", "48d3c0"]),
    ("ror", ["d2c8", "66d3c8", "d3c8", "48d3c8"]),
    ("rcl", ["d2d0", "66d3d0", "d3d0", "48d3d0"]),
    ("rcr", ["d2d8", "66d3d8", "d3d8", "48d3d8"]),
    ("shl", ["d2e0", "66d3e0", "d3e0", "48d3e0"]),
    ("shr", ["d2e8", "66d3e8", "d3e8", "48d3e8"]),
    ("sar", ["d2f8", "66d3f8", "d3f8", "48d3f8"]),
];
const WIDTHS: [u32; 4] = [8, 16, 32, 64];

fn mask(bits: u32) -> u64 {
    u64::MAX >> (64 - bits)
}

fn parity_even(result: u64) -> bool {
    (result & 0xff).count_ones().is_multiple_of(2)
}

fn pack(c: bool, p: bool, a: bool, z: bool, s: bool, o: bool) -> u8 {
    u8::from(c)
        | u8::from(p) << 1
        | u8::from(a) << 2
        | u8::from(z) << 3
        | u8::from(s) << 4
        | u8::from(o) << 5
}

fn signed(value: u64, bits: u32) -> i128 {
    let value = i128::from(value);
    if value >> (bits - 1) & 1 == 1 {
        value - (1_i128 << bits)
    } else {
        value
    }
}

/// Register value after writing `result` to a `bits`-wide operand
/// (SDM 1 3.4.1.1).
fn written(old: u64, result: u64, bits: u32) -> u64 {
    match bits {
        64 => result,
        32 => result,
        _ => (old & !mask(bits)) | result,
    }
}

/// Result (`None` when nothing is written), flags and the defined flags, from
/// the status flag definitions of SDM 1 3.4.3.1 and the "Flags Affected" text of
/// each entry in Volume 2.
fn arithmetic(op: &str, a: u64, b: u64, bits: u32, flags: u8) -> (Option<u64>, u8, u8) {
    let carry = u64::from(flags & CF != 0);
    let limit = 1_i128 << bits;
    let in_range = |exact: i128| -(limit / 2) <= exact && exact < limit / 2;
    let (ua, sa) = (i128::from(a), signed(a, bits));
    let add = |b_value: u64, carry: u64| {
        let exact = ua + i128::from(b_value) + i128::from(carry);
        let result = (exact % limit) as u64;
        let overflow = !in_range(sa + signed(b_value, bits) + i128::from(carry));
        let half = (a & 15) + (b_value & 15) + carry > 15;
        (result, exact >= limit, half, overflow)
    };
    let subtract = |x: u64, y: u64, borrow: u64| {
        let exact = i128::from(x) - i128::from(y) - i128::from(borrow);
        let result = exact.rem_euclid(limit) as u64;
        let overflow = !in_range(signed(x, bits) - signed(y, bits) - i128::from(borrow));
        let half = (x & 15) < (y & 15) + borrow;
        (result, exact < 0, half, overflow)
    };
    let finish = |(result, carry_out, half, overflow): (u64, bool, bool, bool)| {
        let sign = result >> (bits - 1) & 1 == 1;
        let flags = pack(
            carry_out,
            parity_even(result),
            half,
            result == 0,
            sign,
            overflow,
        );
        (result, flags)
    };
    let logic = |result: u64| {
        let (result, flags) = finish((result, false, false, false));
        (result, flags, ALL_FLAGS & !AF)
    };
    match op {
        "add" => {
            let (result, flags) = finish(add(b, 0));
            (Some(result), flags, ALL_FLAGS)
        }
        "adc" => {
            let (result, flags) = finish(add(b, carry));
            (Some(result), flags, ALL_FLAGS)
        }
        "sub" | "cmp" => {
            let (result, flags) = finish(subtract(a, b, 0));
            ((op == "sub").then_some(result), flags, ALL_FLAGS)
        }
        "sbb" => {
            let (result, flags) = finish(subtract(a, b, carry));
            (Some(result), flags, ALL_FLAGS)
        }
        "and" | "test" => {
            let (result, flags, defined) = logic(a & b);
            ((op == "and").then_some(result), flags, defined)
        }
        "or" => {
            let (result, flags, defined) = logic(a | b);
            (Some(result), flags, defined)
        }
        "xor" => {
            let (result, flags, defined) = logic(a ^ b);
            (Some(result), flags, defined)
        }
        "inc" => {
            let (result, new) = finish(add(1, 0));
            (Some(result), new & !CF | flags & CF, ALL_FLAGS)
        }
        "dec" => {
            let (result, new) = finish(subtract(a, 1, 0));
            (Some(result), new & !CF | flags & CF, ALL_FLAGS)
        }
        "neg" => {
            let (result, flags) = finish(subtract(0, a, 0));
            (Some(result), flags, ALL_FLAGS)
        }
        "not" => (Some(!a & mask(bits)), flags, ALL_FLAGS),
        _ => panic!("{op}"),
    }
}

/// The bit loops of SDM 2B "RCL/RCR/ROL/ROR" and "SAL/SAR/SHL/SHR".
fn shift(op: &str, operand: u64, count: u8, bits: u32, flags: u8) -> (u64, u8, u8) {
    let masked = u32::from(count) & if bits == 64 { 0x3f } else { 0x1f };
    if masked == 0 {
        return (operand, flags, ALL_FLAGS);
    }
    let msb = |value: u64| value >> (bits - 1) & 1 == 1;
    let second = |value: u64| value >> (bits - 2) & 1 == 1;
    let turns = match op {
        "rcl" | "rcr" if bits < 32 => masked % (bits + 1),
        "rol" | "ror" => masked % bits,
        _ => masked,
    };
    let (mut value, mut carry) = (operand, flags & CF != 0);
    let rcr_overflow = msb(operand) != carry;
    for _ in 0..turns {
        let (high, low) = (msb(value), value & 1 == 1);
        let into_low = |value: u64, bit: bool| (value << 1) & mask(bits) | u64::from(bit);
        let into_high = |value: u64, bit: bool| value >> 1 | u64::from(bit) << (bits - 1);
        (value, carry) = match op {
            "rol" => (into_low(value, high), carry),
            "ror" => (into_high(value, low), carry),
            "rcl" => (into_low(value, carry), high),
            "rcr" => (into_high(value, carry), low),
            "shl" => (into_low(value, false), high),
            "shr" => (into_high(value, false), low),
            "sar" => (into_high(value, high), low),
            _ => panic!("{op}"),
        };
    }
    match op {
        "rol" => carry = value & 1 == 1,
        "ror" => carry = msb(value),
        _ => {}
    }
    let overflow = match op {
        "rol" | "rcl" | "shl" => msb(value) != carry,
        "ror" => msb(value) != second(value),
        "rcr" => rcr_overflow,
        "shr" => msb(operand),
        "sar" => false,
        _ => panic!("{op}"),
    };
    let one = if masked == 1 { OF } else { 0 };
    if op.starts_with('r') {
        let new = flags & !(CF | OF) | pack(carry, false, false, false, false, overflow);
        return (value, new, ALL_FLAGS & !OF | one);
    }
    let carry_defined = op == "sar" || masked < bits;
    let new = pack(
        carry,
        parity_even(value),
        false,
        value == 0,
        msb(value),
        overflow,
    );
    let defined = PF | ZF | SF | one | if carry_defined { CF } else { 0 };
    (value, new, defined)
}

/// Both engines on one instruction, reusing the DBT's translated block.
struct Bench {
    memory: GuestMemory,
    dbt: DbtEngine,
    runs: usize,
}

impl Bench {
    fn new(hex: &str) -> Self {
        Self {
            memory: Image::new().load(&hex_bytes(hex)),
            dbt: new_dbt(),
            runs: 0,
        }
    }

    /// Whether both engines refuse the instruction as unsupported.
    fn refused(&mut self) -> bool {
        let cpu = initial_cpu();
        let (_, first) = run(Engine::Interpreter, &cpu, &mut self.memory);
        let (_, second) = run_dbt(&mut self.dbt, &cpu, &mut self.memory, BUDGET);
        assert_eq!(first, second);
        matches!(first, ExitReason::IllegalInstruction(_))
    }

    /// Runs with AX/BX/CX-family inputs and compares RAX and the defined flags.
    fn expect(&mut self, what: &str, inputs: [u64; 3], flags: u8, rax: u64, want: (u8, u8)) {
        let mut cpu = initial_cpu();
        (cpu.gpr[0], cpu.gpr[1], cpu.gpr[3]) = (inputs[0], inputs[2], inputs[1]);
        set_flags(&mut cpu.flags, flags);
        let mut wanted = cpu.clone();
        wanted.gpr[0] = rax;
        wanted.rip = 0;
        for engine in [Engine::Interpreter, Engine::Dbt] {
            let (mut got, exit) = match engine {
                Engine::Interpreter => run(engine, &cpu, &mut self.memory),
                _ => run_dbt(&mut self.dbt, &cpu, &mut self.memory, BUDGET),
            };
            assert_eq!(exit, ExitReason::Halt, "{what} on {engine:?}");
            let got_flags = get_flags(&got.flags);
            assert!(
                (got_flags ^ want.0) & want.1 == 0,
                "{what} rax={:x} rbx={:x} rcx={:x} flags={} on {engine:?}: flags={} want {}",
                inputs[0],
                inputs[1],
                inputs[2],
                show_flags(flags, ALL_FLAGS),
                show_flags(got_flags, want.1),
                show_flags(want.0, want.1)
            );
            got.flags = wanted.flags;
            got.rip = 0;
            assert_eq!(got, wanted, "{what} on {engine:?}");
            self.runs += 1;
        }
    }
}

fn boundary_values(bits: u32) -> Vec<u64> {
    let top = 1_u64 << (bits - 1);
    let mut values = vec![
        0,
        1,
        2,
        7,
        8,
        0x0f,
        0x10,
        0x55,
        0x7f,
        0x80,
        0xfe,
        0xff,
        top - 1,
        top,
        top + 1,
        mask(bits) - 1,
        mask(bits),
        0xa5a5_a5a5_a5a5_a5a5 & mask(bits),
    ];
    values.sort_unstable();
    values.dedup();
    values
}

/// Garbage above the operand must not matter and, below 32 bits, must survive.
fn dirty(value: u64, bits: u32) -> u64 {
    value | 0xdead_beef_7654_3210 & !mask(bits)
}

include!("cpu_known_answers_parts/sweeps_arithmetic_tests.rs");
include!("cpu_known_answers_parts/sweeps_packed.rs");
const PACKED: &[(&str, &str, &str)] = &[
    ("paddb", "660ffcca", "660ffcc9"),
    ("paddw", "660ffdca", "660ffdc9"),
    ("paddd", "660ffeca", "660ffec9"),
    ("paddq", "660fd4ca", "660fd4c9"),
    ("psubb", "660ff8ca", "660ff8c9"),
    ("psubw", "660ff9ca", "660ff9c9"),
    ("psubd", "660ffaca", "660ffac9"),
    ("psubq", "660ffbca", "660ffbc9"),
    ("paddsb", "660fecca", "660fecc9"),
    ("paddsw", "660fedca", "660fedc9"),
    ("paddusb", "660fdcca", "660fdcc9"),
    ("paddusw", "660fddca", "660fddc9"),
    ("psubsb", "660fe8ca", "660fe8c9"),
    ("psubsw", "660fe9ca", "660fe9c9"),
    ("psubusb", "660fd8ca", "660fd8c9"),
    ("psubusw", "660fd9ca", "660fd9c9"),
    ("pmullw", "660fd5ca", "660fd5c9"),
    ("pmulhw", "660fe5ca", "660fe5c9"),
    ("pmulhuw", "660fe4ca", "660fe4c9"),
    ("pmuludq", "660ff4ca", "660ff4c9"),
    ("pmaddwd", "660ff5ca", "660ff5c9"),
    ("psadbw", "660ff6ca", "660ff6c9"),
    ("pavgb", "660fe0ca", "660fe0c9"),
    ("pavgw", "660fe3ca", "660fe3c9"),
    ("pminub", "660fdaca", "660fdac9"),
    ("pmaxub", "660fdeca", "660fdec9"),
    ("pminsw", "660feaca", "660feac9"),
    ("pmaxsw", "660feeca", "660feec9"),
    ("pcmpeqb", "660f74ca", "660f74c9"),
    ("pcmpeqw", "660f75ca", "660f75c9"),
    ("pcmpeqd", "660f76ca", "660f76c9"),
    ("pcmpgtb", "660f64ca", "660f64c9"),
    ("pcmpgtw", "660f65ca", "660f65c9"),
    ("pcmpgtd", "660f66ca", "660f66c9"),
    ("pand", "660fdbca", "660fdbc9"),
    ("pandn", "660fdfca", "660fdfc9"),
    ("por", "660febca", "660febc9"),
    ("pxor", "660fefca", "660fefc9"),
    ("psllw", "660ff1ca", "660ff1c9"),
    ("pslld", "660ff2ca", "660ff2c9"),
    ("psllq", "660ff3ca", "660ff3c9"),
    ("psrlw", "660fd1ca", "660fd1c9"),
    ("psrld", "660fd2ca", "660fd2c9"),
    ("psrlq", "660fd3ca", "660fd3c9"),
    ("psraw", "660fe1ca", "660fe1c9"),
    ("psrad", "660fe2ca", "660fe2c9"),
    ("packsswb", "660f63ca", "660f63c9"),
    ("packssdw", "660f6bca", "660f6bc9"),
    ("packuswb", "660f67ca", "660f67c9"),
    ("punpcklbw", "660f60ca", "660f60c9"),
    ("punpcklwd", "660f61ca", "660f61c9"),
    ("punpckldq", "660f62ca", "660f62c9"),
    ("punpcklqdq", "660f6cca", "660f6cc9"),
    ("punpckhbw", "660f68ca", "660f68c9"),
    ("punpckhwd", "660f69ca", "660f69c9"),
    ("punpckhdq", "660f6aca", "660f6ac9"),
    ("punpckhqdq", "660f6dca", "660f6dc9"),
];
const PACKED_IMMEDIATE: &[(&str, &str)] = &[
    ("psllw", "660f71f1"),
    ("pslld", "660f72f1"),
    ("psllq", "660f73f1"),
    ("psrlw", "660f71d1"),
    ("psrld", "660f72d1"),
    ("psrlq", "660f73d1"),
    ("psraw", "660f71e1"),
    ("psrad", "660f72e1"),
    ("pslldq", "660f73f9"),
    ("psrldq", "660f73d9"),
    ("pshufd", "660f70ca"),
    ("pshuflw", "f20f70ca"),
    ("pshufhw", "f30f70ca"),
    ("shufps", "0fc6ca"),
    ("shufpd", "660fc6ca"),
];
const FLOAT: &[(&str, [&str; 2])] = &[
    ("add", ["f30f58ca", "f20f58ca"]),
    ("sub", ["f30f5cca", "f20f5cca"]),
    ("mul", ["f30f59ca", "f20f59ca"]),
    ("div", ["f30f5eca", "f20f5eca"]),
    ("sqrt", ["f30f51ca", "f20f51ca"]),
    ("min", ["f30f5dca", "f20f5dca"]),
    ("max", ["f30f5fca", "f20f5fca"]),
];

include!("cpu_known_answers_parts/sweeps_multiply_divide.rs");
include!("cpu_known_answers_parts/sweeps_float.rs");
// ---------------------------------------------------------------------------
// Instruction fetch
// ---------------------------------------------------------------------------

/// Places `code` so that it ends where `CODE`'s page does, then runs it.
fn run_at_page_end(
    engine: Engine,
    code: &[u8],
    second_page: Option<(MemoryPermissions, &[u8])>,
) -> (CpuState, ExitReason, u64) {
    let start = PAGE - code.len();
    let mut page = vec![0xcc; PAGE];
    page[start..].copy_from_slice(code);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(CODE, PAGE, MemoryPermissions::READ_EXECUTE, &page)
        .expect("map code");
    if let Some((permissions, bytes)) = second_page {
        memory
            .map_region_with_data(CODE + PAGE as u64, PAGE, permissions, bytes)
            .expect("map second page");
    }
    let mut cpu = initial_cpu();
    cpu.rip = CODE + start as u64;
    let (cpu, exit) = run(engine, &cpu, &mut memory);
    (cpu, exit, CODE + start as u64)
}

/// `mov eax, 5` then `mov rbx, imm64` cut off after three bytes.
const TRUNCATED: [u8; 8] = [0xb8, 5, 0, 0, 0, 0x48, 0xbb, 0x11];

#[test]
fn instruction_spanning_two_executable_pages_executes() {
    // SDM 1 3.2.1: the linear address space is contiguous across pages.
    let rest = [0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0xf4];
    for engine in ENGINES {
        let second = Some((MemoryPermissions::READ_EXECUTE, &rest[..]));
        let (cpu, exit, _) = run_at_page_end(engine, &TRUNCATED, second);
        assert_eq!(exit, ExitReason::Halt, "{engine:?}");
        assert_eq!(cpu.gpr[0], 5, "{engine:?}");
        assert_eq!(cpu.gpr[3], 0x8877_6655_4433_2211, "{engine:?}");
    }
}

#[test]
fn fetch_fault_is_precise_and_after_completed_instructions() {
    // SDM 3A 7.5 and 7.15 (Interrupt 14, instruction fetch).
    let next = CODE + PAGE as u64;
    for engine in ENGINES {
        let (cpu, exit, start) = run_at_page_end(engine, &TRUNCATED, None);
        let unmapped = ExitReason::MemoryFault(MemoryError::UnmappedAddress(next));
        assert_eq!(exit, unmapped, "{engine:?}");
        assert_eq!((cpu.gpr[0], cpu.rip), (5, start + 5), "{engine:?}");
        assert_eq!(cpu.gpr[3], initial_cpu().gpr[3], "{engine:?}");

        let second = Some((MemoryPermissions::READ_WRITE, &[0x22; 16][..]));
        let (cpu, exit, start) = run_at_page_end(engine, &TRUNCATED, second);
        let denied = ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address: next,
            required: "execute",
        });
        assert_eq!(exit, denied, "{engine:?}");
        assert_eq!((cpu.gpr[0], cpu.rip), (5, start + 5), "{engine:?}");
    }
}

/// SDM 3A 11.1.3 option 1: store the new code, jump, then execute it.
fn self_modified_result(engine: Engine) -> (u64, u64, ExitReason) {
    // call f; mov ecx, eax; mov byte ptr [f+1], 2; jmp +0; call f; hlt;
    // f: mov eax, 1; ret
    let code = hex_bytes("e81100000089c1c6050900000002eb00e801000000f4b801000000c3");
    let mut page = vec![0xcc; PAGE];
    page[..code.len()].copy_from_slice(&code);
    let mut memory = Image::new().load(&[]);
    let base = CODE + 0x10_0000 + 0x8_0000;
    memory
        .map_region_with_data(base, PAGE, MemoryPermissions::READ_WRITE_EXECUTE, &page)
        .expect("map code");
    let mut cpu = initial_cpu();
    cpu.rip = base;
    let (cpu, exit) = run(engine, &cpu, &mut memory);
    (cpu.gpr[1], cpu.gpr[0], exit)
}

#[test]
fn interpreter_executes_modified_code_after_a_jump() {
    let wanted = (1, 2, ExitReason::Halt);
    assert_eq!(self_modified_result(Engine::Interpreter), wanted);
}

/// The DBT must not keep running the block it translated before the store (#84).
#[test]
fn dbt_executes_modified_code_after_a_jump() {
    for engine in [Engine::Dbt, Engine::DbtStepped] {
        let wanted = (1, 2, ExitReason::Halt);
        assert_eq!(self_modified_result(engine), wanted, "{engine:?}");
    }
}
