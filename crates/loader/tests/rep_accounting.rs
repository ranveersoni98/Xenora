// SPDX-License-Identifier: GPL-3.0-or-later

//! Differential accounting for repeated string instructions.
//!
//! The interpreter is the reference: a repeated string instruction runs one
//! element per step and stays on the instruction while it repeats (see
//! `tests/cpu_rep.rs` and `tests/cpu_string_compare.rs`). This file drives the
//! interpreter and every standalone DBT configuration with the *same*
//! sequence of small step budgets and, after every slice, checks the engine
//! against an independent byte-array model at the boundary the engine's own
//! retirement count claims to have reached:
//!
//! * CPU state (general registers, RIP, the six status flags, DF),
//! * the guest memory the model has written so far,
//! * the cumulative retirement count, and
//! * the exit reason (a budget cut versus a completed program).
//!
//! Nothing here decodes or calls the production semantics; the model is
//! written from the Intel SDM operation descriptions of MOVS, STOS, CMPS,
//! SCAS and REP/REPE/REPNE. A slice that retires more or fewer instructions
//! than the work it performed is a discrepancy even when the final memory and
//! registers happen to match.

use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, RFlags};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};

const ENTRY: u64 = 0x1000;
const DATA: u64 = 0x8000;
const PAGE: usize = 0x1000;
const SPAN: usize = 2 * PAGE;

const RAX: usize = 0;
const RCX: usize = 1;
const RSI: usize = 6;
const RDI: usize = 7;

const HLT: u8 = 0xF4;

const FLAGS: RFlags = RFlags {
    cf: true,
    zf: false,
    sf: true,
    of: true,
    pf: false,
    af: true,
};

const COUNTS: [u64; 8] = [0, 1, 63, 64, 65, 127, 128, 129];
const SIZES: [u64; 4] = [1, 2, 4, 8];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Movs,
    Stos,
    Cmps,
    Scas,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Repeat {
    /// F3: REP for MOVS/STOS, REPE/REPZ for CMPS/SCAS.
    Rep,
    /// F2: REPNE/REPNZ, only defined for CMPS/SCAS.
    Repne,
}

impl Repeat {
    fn repeats_while_zero(self) -> bool {
        self == Repeat::Rep
    }
}

fn encode(kind: Kind, size: u64, repeat: Repeat) -> Vec<u8> {
    let mut code = Vec::new();
    code.push(match repeat {
        Repeat::Rep => 0xF3,
        Repeat::Repne => 0xF2,
    });
    match size {
        2 => code.push(0x66),
        8 => code.push(0x48),
        _ => {}
    }
    let byte = size == 1;
    code.push(match kind {
        Kind::Movs if byte => 0xA4,
        Kind::Movs => 0xA5,
        Kind::Stos if byte => 0xAA,
        Kind::Stos => 0xAB,
        Kind::Cmps if byte => 0xA6,
        Kind::Cmps => 0xA7,
        Kind::Scas if byte => 0xAE,
        Kind::Scas => 0xAF,
    });
    code
}

/// The standalone DBT configurations available to a test.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EngineKind {
    Plain,
    Linking,
    NativePublication,
}

const ENGINES: [EngineKind; 3] = [
    EngineKind::Plain,
    EngineKind::Linking,
    EngineKind::NativePublication,
];

fn make_engine(kind: EngineKind) -> DbtEngine {
    let mut engine = match kind {
        EngineKind::Plain | EngineKind::Linking => DbtEngine::new(256 * 1024).unwrap(),
        EngineKind::NativePublication => {
            DbtEngine::new_with_native_branch_publication(256 * 1024).unwrap()
        }
    };
    if kind == EngineKind::Linking {
        engine.set_block_linking(true);
    }
    engine
}

// ---------------------------------------------------------------------------
// Guest memory
// ---------------------------------------------------------------------------

fn code_memory(code: &[u8], data: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(DATA, SPAN, MemoryPermissions::READ_WRITE, data)
        .unwrap();
    memory
}

/// The upper page is read-only, so a write that crosses `DATA + PAGE` faults.
fn write_fault_memory(code: &[u8], data: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_WRITE, &data[..PAGE])
        .unwrap();
    memory
        .map_region_with_data(
            DATA + PAGE as u64,
            PAGE,
            MemoryPermissions::READ_ONLY,
            &data[PAGE..],
        )
        .unwrap();
    memory
}

/// The lower page is read-only, for a backward store that crosses it.
fn backward_fault_memory(code: &[u8], data: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_ONLY, &data[..PAGE])
        .unwrap();
    memory
        .map_region_with_data(
            DATA + PAGE as u64,
            PAGE,
            MemoryPermissions::READ_WRITE,
            &data[PAGE..],
        )
        .unwrap();
    memory
}

// ---------------------------------------------------------------------------
// Independent byte-array model
// ---------------------------------------------------------------------------

fn element(data: &[u8], address: u64, size: u64) -> u64 {
    let at = (address - DATA) as usize;
    let mut value = [0; 8];
    value[..size as usize].copy_from_slice(&data[at..at + size as usize]);
    u64::from_le_bytes(value)
}

/// The six status flags of `a - b` on `bytes`-byte operands, as CMP sets them
/// (Intel SDM Vol. 1 appendix A and Vol. 2A, CMP), from 128-bit arithmetic.
fn compare(a: u64, b: u64, bytes: u64) -> RFlags {
    let bits = 8 * bytes as u32;
    let modulus = 1i128 << bits;
    let (a, b) = (i128::from(a) % modulus, i128::from(b) % modulus);
    let signed = |value: i128| {
        if value >= modulus / 2 {
            value - modulus
        } else {
            value
        }
    };
    let result = (a - b).rem_euclid(modulus);
    let exact = signed(a) - signed(b);
    RFlags {
        cf: a < b,
        zf: result == 0,
        sf: result >= modulus / 2,
        of: exact < -modulus / 2 || exact >= modulus / 2,
        pf: (result & 0xFF).count_ones() % 2 == 0,
        af: (a & 0xF) < (b & 0xF),
    }
}

/// One guest program `[rep] op; hlt`, executed one architectural step at a
/// time. A repeated element is one step, a repeated instruction with a zero
/// count is one step, and the HLT is one step.
struct Model {
    cpu: CpuState,
    kind: Kind,
    size: u64,
    repeat: Repeat,
    data: Vec<u8>,
    next: u64,
    rep_done: bool,
    halted: bool,
    steps: u64,
    dirty: Option<(usize, usize)>,
}

impl Model {
    fn new(cpu: CpuState, kind: Kind, size: u64, repeat: Repeat, data: Vec<u8>, next: u64) -> Self {
        Self {
            cpu,
            kind,
            size,
            repeat,
            data,
            next,
            rep_done: false,
            halted: false,
            steps: 0,
            dirty: None,
        }
    }

    fn write(&mut self, address: u64, size: u64, value: u64) {
        let at = (address - DATA) as usize;
        let bytes = value.to_le_bytes();
        self.data[at..at + size as usize].copy_from_slice(&bytes[..size as usize]);
        let hi = at + size as usize;
        self.dirty = Some(match self.dirty {
            None => (at, hi),
            Some((lo, old_hi)) => (lo.min(at), old_hi.max(hi)),
        });
    }

    fn step(&mut self) {
        if self.halted {
            return;
        }
        if self.rep_done {
            self.halted = true;
            self.cpu.rip += 1;
            self.steps += 1;
            return;
        }
        if self.cpu.gpr[RCX] == 0 {
            // A repeated instruction with a zero count is one step that
            // touches no memory and retires no element.
            self.rep_done = true;
            self.cpu.rip = self.next;
            self.steps += 1;
            return;
        }
        let size = self.size;
        let step = if self.cpu.df {
            size.wrapping_neg()
        } else {
            size
        };
        let (rsi, rdi) = (self.cpu.gpr[RSI], self.cpu.gpr[RDI]);
        match self.kind {
            Kind::Movs => {
                let value = element(&self.data, rsi, size);
                self.write(rdi, size, value);
                self.cpu.gpr[RSI] = rsi.wrapping_add(step);
                self.cpu.gpr[RDI] = rdi.wrapping_add(step);
            }
            Kind::Stos => {
                let value = self.cpu.gpr[RAX];
                self.write(rdi, size, value);
                self.cpu.gpr[RDI] = rdi.wrapping_add(step);
            }
            Kind::Cmps => {
                let source = element(&self.data, rsi, size);
                let target = element(&self.data, rdi, size);
                self.cpu.flags = compare(source, target, size);
                self.cpu.gpr[RSI] = rsi.wrapping_add(step);
                self.cpu.gpr[RDI] = rdi.wrapping_add(step);
            }
            Kind::Scas => {
                let mask = u64::MAX >> (64 - 8 * size);
                let accumulator = self.cpu.gpr[RAX] & mask;
                let target = element(&self.data, rdi, size);
                self.cpu.flags = compare(accumulator, target, size);
                self.cpu.gpr[RDI] = rdi.wrapping_add(step);
            }
        }
        self.cpu.gpr[RCX] -= 1;
        let stop = if self.cpu.gpr[RCX] == 0 {
            true
        } else if matches!(self.kind, Kind::Cmps | Kind::Scas) {
            if self.repeat.repeats_while_zero() {
                !self.cpu.flags.zf
            } else {
                self.cpu.flags.zf
            }
        } else {
            false
        };
        self.steps += 1;
        if stop {
            self.rep_done = true;
            self.cpu.rip = self.next;
        }
    }

    /// Advance to `steps` total steps. Returns false when the program cannot
    /// retire that many, which is itself a discrepancy.
    fn advance_to(&mut self, steps: u64) -> bool {
        while self.steps < steps {
            if self.halted {
                return false;
            }
            self.step();
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Comparison helpers
// ---------------------------------------------------------------------------

/// The architectural part of `CpuState`. The non-architectural internals that
/// exist only to make a budget split invisible (`repeat_flags`, x87 scratch,
/// the MONITORX word) are checked through their observable effect instead.
fn architectural(cpu: &CpuState) -> ([u64; 16], u64, RFlags, bool, u64, u64) {
    (
        cpu.gpr,
        cpu.rip,
        cpu.flags,
        cpu.df,
        cpu.fs_base,
        cpu.gs_base,
    )
}

fn summary(cpu: &CpuState) -> String {
    format!(
        "rax={:#018x} rcx={:#x} rsi={:#x} rdi={:#x} rip={:#x} df={} flags={:?}",
        cpu.gpr[RAX], cpu.gpr[RCX], cpu.gpr[RSI], cpu.gpr[RDI], cpu.rip, cpu.df, cpu.flags
    )
}

#[derive(Default)]
struct Report {
    failures: Vec<String>,
}

impl Report {
    fn fail(&mut self, message: String) {
        if self.failures.len() < 400 {
            self.failures.push(message);
        }
    }

    fn finish(self, test: &str) {
        if !self.failures.is_empty() {
            panic!(
                "{}: {} discrepancy(ies)\n{}",
                test,
                self.failures.len(),
                self.failures.join("\n")
            );
        }
    }
}

/// Run `run` with the shared budget schedule, checking after every slice that
/// the engine is exactly where its cumulative retirement count says it is.
fn drive<F>(
    report: &mut Report,
    label: &str,
    mut run: F,
    cpu: &CpuState,
    memory: &GuestMemory,
    model: &mut Model,
    terminal: ExitReason,
) where
    F: FnMut(&mut CpuState, &mut GuestMemory, usize) -> ExecutionResult,
{
    const BUDGETS: [usize; 5] = [1, 2, 3, 5, 7];
    let mut cpu = cpu.clone();
    let mut memory = memory.clone();
    let mut retired = 0u64;
    let mut slice = 0usize;
    loop {
        let budget = BUDGETS[slice % BUDGETS.len()];
        let result = run(&mut cpu, &mut memory, budget);
        retired += result.instructions_executed as u64;
        if !model.advance_to(retired) {
            report.fail(format!(
                "{label}: slice {slice} retired {retired} steps, more than the program can retire"
            ));
            return;
        }
        if architectural(&cpu) != architectural(&model.cpu) {
            report.fail(format!(
                "{label}: slice {slice} after {retired} retired step(s)\n  \
                 expected {}\n  actual   {}",
                summary(&model.cpu),
                summary(&cpu)
            ));
            return;
        }
        if let Some((lo, hi)) = model.dirty {
            let mut actual = vec![0; hi - lo];
            memory.read_bytes(DATA + lo as u64, &mut actual).unwrap();
            if actual != model.data[lo..hi] {
                report.fail(format!(
                    "{label}: slice {slice} memory differs in {lo:#x}..{hi:#x} after {retired} step(s)"
                ));
                return;
            }
        }
        if result.exit_reason != ExitReason::StepLimitExceeded {
            if result.exit_reason != terminal {
                report.fail(format!(
                    "{label}: slice {slice} exit {:?}, expected {:?}",
                    result.exit_reason, terminal
                ));
            }
            if terminal == ExitReason::Halt && !model.halted {
                report.fail(format!(
                    "{label}: slice {slice} halted after {retired} retired step(s), model still has work"
                ));
            }
            return;
        }
        if result.instructions_executed == 0 {
            report.fail(format!(
                "{label}: slice {slice} made no progress and asked to be resumed"
            ));
            return;
        }
        slice += 1;
        if slice > 1_000_000 {
            report.fail(format!("{label}: runaway resumption"));
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Case construction
// ---------------------------------------------------------------------------

/// Deterministic generator (xorshift64*).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

struct Case {
    label: String,
    code: Vec<u8>,
    cpu: CpuState,
    data: Vec<u8>,
    kind: Kind,
    size: u64,
    repeat: Repeat,
}

fn initial_cpu(count: u64, rsi: u64, rdi: u64, rax: u64, df: bool) -> CpuState {
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.gpr[RAX] = rax;
    cpu.gpr[RCX] = count;
    cpu.gpr[RSI] = rsi;
    cpu.gpr[RDI] = rdi;
    cpu.df = df;
    cpu.flags = FLAGS;
    cpu.rip = ENTRY;
    cpu
}

/// Fill the compared ranges so that a REPE runs over equal elements and a
/// REPNE over unequal ones. An odd `turn` flips one element, which stops the
/// repeat early.
fn prepare(
    kind: Kind,
    repeat: Repeat,
    size: u64,
    rsi: u64,
    rdi: u64,
    rax: u64,
    count: u64,
    turn: Option<u64>,
    df: bool,
    data: &mut [u8],
) {
    let step = if df { size.wrapping_neg() } else { size };
    let mask = u64::MAX >> (64 - 8 * size);
    for index in 0..count {
        let offset = step.wrapping_mul(index);
        let flip = turn == Some(index);
        match kind {
            Kind::Movs | Kind::Stos => {}
            Kind::Cmps => {
                let source = element(data, rsi.wrapping_add(offset), size);
                let equal = repeat.repeats_while_zero() != flip;
                let value = if equal { source } else { source ^ 1 };
                let at = (rdi.wrapping_add(offset) - DATA) as usize;
                data[at..at + size as usize].copy_from_slice(&value.to_le_bytes()[..size as usize]);
            }
            Kind::Scas => {
                let accumulator = rax & mask;
                let equal = repeat.repeats_while_zero() != flip;
                let value = if equal { accumulator } else { accumulator ^ 1 };
                let at = (rdi.wrapping_add(offset) - DATA) as usize;
                data[at..at + size as usize].copy_from_slice(&value.to_le_bytes()[..size as usize]);
            }
        }
    }
}

fn make_case(
    random: &mut Random,
    kind: Kind,
    size: u64,
    repeat: Repeat,
    count: u64,
    df: bool,
) -> Case {
    let overlap = kind == Kind::Movs && count % 2 == 1 && count > 1;
    let offset = (count % 3) * size + 2 * size;
    let (rsi, rdi) = if df {
        let rsi = DATA + PAGE as u64 + offset;
        (rsi, rsi + if overlap { 2 } else { 0x300 })
    } else {
        let rsi = DATA + PAGE as u64 - offset;
        (rsi, rsi + if overlap { 2 } else { 0x300 })
    };
    // STOS has no source; give it a destination across the boundary too.
    let (rsi, rdi) = if kind == Kind::Stos {
        (DATA + 0x100, rsi)
    } else if kind == Kind::Scas {
        (DATA + 0x100, rsi)
    } else {
        (rsi, rdi)
    };
    let rax = 0x1122_3344_5566_7788u64;
    let turn = if matches!(kind, Kind::Cmps | Kind::Scas) && count % 2 == 1 && count > 1 {
        Some(count / 2)
    } else {
        None
    };
    let mut data = random.bytes(SPAN);
    prepare(
        kind, repeat, size, rsi, rdi, rax, count, turn, df, &mut data,
    );
    let mut code = encode(kind, size, repeat);
    code.push(HLT);
    let cpu = initial_cpu(count, rsi, rdi, rax, df);
    Case {
        label: format!(
            "{kind:?} size {size} {repeat:?} count {count} df={} overlap={overlap} turn={turn:?}",
            u8::from(df)
        ),
        code,
        cpu,
        data,
        kind,
        size,
        repeat,
    }
}

fn run_case(report: &mut Report, case: &Case, engines: &[EngineKind]) {
    let memory = code_memory(&case.code, &case.data);
    // The code ends with HLT; `next` is its address.
    let next = ENTRY + case.code.len() as u64 - 1;

    let mut model = Model::new(
        case.cpu.clone(),
        case.kind,
        case.size,
        case.repeat,
        case.data.clone(),
        next,
    );
    drive(
        report,
        &format!("interpreter: {}", case.label),
        |cpu, memory, budget| {
            let result = Interpreter::new(cpu.clone(), memory, budget).run();
            *cpu = result.final_state.clone();
            result
        },
        &case.cpu,
        &memory,
        &mut model,
        ExitReason::Halt,
    );

    for &engine_kind in engines {
        let mut engine = make_engine(engine_kind);
        let mut model = Model::new(
            case.cpu.clone(),
            case.kind,
            case.size,
            case.repeat,
            case.data.clone(),
            next,
        );
        drive(
            report,
            &format!("DBT {engine_kind:?}: {}", case.label),
            |cpu, memory, budget| engine.run(cpu, memory, budget),
            &case.cpu,
            &memory,
            &mut model,
            ExitReason::Halt,
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn movs_and_stos_counts_widths_directions_and_boundaries() {
    let mut random = Random(0x5EED_0001);
    let mut report = Report::default();
    for kind in [Kind::Movs, Kind::Stos] {
        for size in SIZES {
            for df in [false, true] {
                for count in COUNTS {
                    let case = make_case(&mut random, kind, size, Repeat::Rep, count, df);
                    run_case(&mut report, &case, &ENGINES);
                }
            }
        }
    }
    report.finish("movs_and_stos");
}

#[test]
fn cmps_and_scas_counts_widths_directions_and_boundaries() {
    let mut random = Random(0x5EED_0002);
    let mut report = Report::default();
    for kind in [Kind::Cmps, Kind::Scas] {
        for repeat in [Repeat::Rep, Repeat::Repne] {
            for size in SIZES {
                for df in [false, true] {
                    for count in COUNTS {
                        let case = make_case(&mut random, kind, size, repeat, count, df);
                        run_case(&mut report, &case, &ENGINES);
                    }
                }
            }
        }
    }
    report.finish("cmps_and_scas");
}

#[test]
fn a_count_larger_than_a_page_is_retired_element_by_element() {
    let mut random = Random(0x5EED_0003);
    let mut report = Report::default();
    for kind in [Kind::Movs, Kind::Stos] {
        for df in [false, true] {
            // 4097 elements of one byte cross a page and exceed a page.
            let count = 4097u64;
            let (rsi, rdi) = if df {
                (DATA + 0x1800, DATA + 0x1F00)
            } else {
                (DATA + 0x100, DATA + 0x800)
            };
            let rax = 0x1122_3344_5566_7788u64;
            let data = random.bytes(SPAN);
            let mut code = encode(kind, 1, Repeat::Rep);
            code.push(HLT);
            let cpu = initial_cpu(count, rsi, rdi, rax, df);
            let case = Case {
                label: format!("{kind:?} size 1 count {count} df={}", u8::from(df)),
                code,
                cpu,
                data,
                kind,
                size: 1,
                repeat: Repeat::Rep,
            };
            run_case(&mut report, &case, &ENGINES);
        }
    }
    report.finish("large_count");
}

/// One memory-fault program. `done` is the number of whole elements that fit
/// before the protected boundary; the faulting element must change nothing.
struct FaultCase {
    label: &'static str,
    code: Vec<u8>,
    cpu: CpuState,
    data: Vec<u8>,
    kind: Kind,
    size: u64,
    repeat: Repeat,
    done: u64,
    memory: FaultMemory,
}

#[derive(Clone, Copy)]
enum FaultMemory {
    WriteUpper,
    WriteLower,
    UnmappedSource,
}

fn make_fault_case(
    random: &mut Random,
    label: &'static str,
    kind: Kind,
    size: u64,
    df: bool,
    count: u64,
    (rsi, rdi): (u64, u64),
    memory_kind: FaultMemory,
    done: u64,
) -> FaultCase {
    let rax = 0x1122_3344_5566_7788u64;
    let data = random.bytes(SPAN);
    let mut code = encode(kind, size, Repeat::Rep);
    code.push(HLT);
    let cpu = initial_cpu(count, rsi, rdi, rax, df);
    FaultCase {
        label,
        code,
        cpu,
        data,
        kind,
        size,
        repeat: Repeat::Rep,
        done,
        memory: memory_kind,
    }
}

fn fault_memory(case: &FaultCase) -> GuestMemory {
    match case.memory {
        FaultMemory::WriteUpper => write_fault_memory(&case.code, &case.data),
        FaultMemory::WriteLower => backward_fault_memory(&case.code, &case.data),
        FaultMemory::UnmappedSource => {
            let mut memory = GuestMemory::new();
            memory
                .map_region_with_data(
                    ENTRY,
                    case.code.len(),
                    MemoryPermissions::READ_EXECUTE,
                    &case.code,
                )
                .unwrap();
            // Only the lower page is mapped; the source runs off its end.
            memory
                .map_region_with_data(
                    DATA,
                    PAGE,
                    MemoryPermissions::READ_WRITE,
                    &case.data[..PAGE],
                )
                .unwrap();
            memory
        }
    }
}

/// How much of the two-page span can be read back for this mapping.
fn readable_span(case: &FaultCase) -> usize {
    match case.memory {
        FaultMemory::WriteUpper | FaultMemory::WriteLower => SPAN,
        FaultMemory::UnmappedSource => PAGE,
    }
}

struct FaultOutcome {
    reason: ExitReason,
    cpu: CpuState,
    memory: Vec<u8>,
    retired: usize,
}

/// Check one run against the model and, after the first, against the
/// interpreter's outcome.
fn check_fault(
    report: &mut Report,
    case: &FaultCase,
    model: &Model,
    expected: &CpuState,
    name: &str,
    outcome: FaultOutcome,
    reference: Option<&FaultOutcome>,
) {
    let error = match outcome.reason {
        ExitReason::MemoryFault(error) => error,
        other => {
            report.fail(format!(
                "{}: {name}: exit {other:?}, expected a memory fault",
                case.label
            ));
            return;
        }
    };
    let wanted = match case.memory {
        FaultMemory::WriteUpper | FaultMemory::WriteLower => {
            matches!(error, MemoryError::PermissionViolation { .. })
        }
        FaultMemory::UnmappedSource => matches!(error, MemoryError::UnmappedAddress(_)),
    };
    if !wanted {
        report.fail(format!(
            "{}: {name}: fault {error:?} has the wrong kind",
            case.label
        ));
    }
    if architectural(&outcome.cpu) != architectural(expected) {
        report.fail(format!(
            "{}: {name}: state at the fault\n  expected {}\n  actual   {}",
            case.label,
            summary(expected),
            summary(&outcome.cpu)
        ));
    }
    if outcome.memory != model.data[..outcome.memory.len()] {
        let at = outcome
            .memory
            .iter()
            .zip(&model.data)
            .position(|(a, b)| a != b)
            .unwrap();
        report.fail(format!(
            "{}: {name}: memory differs at {:#x} at the fault",
            case.label,
            DATA + at as u64
        ));
    }
    if outcome.retired as u64 != case.done {
        report.fail(format!(
            "{}: {name}: retired {} instruction(s) but completed {} element(s)",
            case.label, outcome.retired, case.done
        ));
    }
    if let Some(reference) = reference {
        if outcome.reason != reference.reason {
            report.fail(format!(
                "{}: {name}: fault {:?} differs from the interpreter's {:?}",
                case.label, outcome.reason, reference.reason
            ));
        }
        if architectural(&outcome.cpu) != architectural(&reference.cpu) {
            report.fail(format!(
                "{}: {name}: state differs from the interpreter\n  interpreter {}\n  {name}       {}",
                case.label,
                summary(&reference.cpu),
                summary(&outcome.cpu)
            ));
        }
        if outcome.memory != reference.memory {
            report.fail(format!(
                "{}: {name}: memory differs from the interpreter",
                case.label
            ));
        }
        if outcome.retired != reference.retired {
            report.fail(format!(
                "{}: {name}: retired {} instruction(s), the interpreter retired {}",
                case.label, outcome.retired, reference.retired
            ));
        }
    }
}

fn run_fault_case(report: &mut Report, case: &FaultCase) {
    let memory = fault_memory(case);
    // The code ends with HLT; `next` is its address.
    let next = ENTRY + case.code.len() as u64 - 1;
    let mut model = Model::new(
        case.cpu.clone(),
        case.kind,
        case.size,
        case.repeat,
        case.data.clone(),
        next,
    );
    assert!(
        model.advance_to(case.done),
        "{}: model too short",
        case.label
    );
    // The faulting element changed nothing, so RIP is still on the
    // instruction and the status flags are the ones it began with.
    let mut expected = model.cpu.clone();
    expected.rip = ENTRY;
    expected.flags = case.cpu.flags;

    let readable = readable_span(case);
    let interpreter = {
        let mut interpreted = memory.clone();
        let result = Interpreter::new(case.cpu.clone(), &mut interpreted, 100_000).run();
        let mut bytes = vec![0; readable];
        interpreted.read_bytes(DATA, &mut bytes).unwrap();
        FaultOutcome {
            reason: result.exit_reason,
            cpu: result.final_state,
            memory: bytes,
            retired: result.instructions_executed,
        }
    };
    check_fault(
        report,
        case,
        &model,
        &expected,
        "interpreter",
        interpreter,
        None,
    );
    // `interpreter` was moved into the check above; run it once more for the
    // reference the engines are compared against.
    let reference = {
        let mut interpreted = memory.clone();
        let result = Interpreter::new(case.cpu.clone(), &mut interpreted, 100_000).run();
        let mut bytes = vec![0; readable];
        interpreted.read_bytes(DATA, &mut bytes).unwrap();
        FaultOutcome {
            reason: result.exit_reason,
            cpu: result.final_state,
            memory: bytes,
            retired: result.instructions_executed,
        }
    };

    for engine_kind in ENGINES {
        let mut engine = make_engine(engine_kind);
        let mut cpu = case.cpu.clone();
        let mut translated = memory.clone();
        let result = engine.run(&mut cpu, &mut translated, 100_000);
        let mut bytes = vec![0; readable];
        translated.read_bytes(DATA, &mut bytes).unwrap();
        let outcome = FaultOutcome {
            reason: result.exit_reason,
            cpu,
            memory: bytes,
            retired: result.instructions_executed,
        };
        check_fault(
            report,
            case,
            &model,
            &expected,
            &format!("DBT {engine_kind:?}"),
            outcome,
            Some(&reference),
        );
    }
}

#[test]
fn a_mid_operation_fault_reports_the_same_state_and_retirement() {
    let mut random = Random(0x5EED_0004);
    let mut report = Report::default();
    let cases = [
        // rep stosd forward into the read-only upper page: two dwords fit.
        make_fault_case(
            &mut random,
            "stosd forward into a read-only page",
            Kind::Stos,
            4,
            false,
            10,
            (0, DATA + PAGE as u64 - 8),
            FaultMemory::WriteUpper,
            2,
        ),
        // rep movsb from an unmapped source: four bytes fit.
        make_fault_case(
            &mut random,
            "movsb from an unmapped source",
            Kind::Movs,
            1,
            false,
            10,
            (DATA + PAGE as u64 - 4, DATA + 0x100),
            FaultMemory::UnmappedSource,
            4,
        ),
        // rep movsq backward into the read-only lower page: three qwords fit.
        make_fault_case(
            &mut random,
            "movsq backward into a read-only page",
            Kind::Movs,
            8,
            true,
            10,
            (DATA + PAGE as u64 + 16, DATA + PAGE as u64 + 16),
            FaultMemory::WriteLower,
            3,
        ),
    ];
    for case in &cases {
        run_fault_case(&mut report, case);
    }
    report.finish("faults");
}
