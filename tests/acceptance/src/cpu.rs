// SPDX-License-Identifier: GPL-3.0-or-later

//! V1: dual-engine CPU acceptance.
//!
//! The original guest in `fixtures/pe/acceptance-cpu` is entered directly with
//! the Win64 calling convention. Each workload runs on the interpreter, on a
//! cold DBT, again on the warm DBT and on a DBT with block linking off. Every
//! run must match the host oracle and preserve the registers Win64 requires,
//! and every engine must end in the same architectural and memory state.

use std::ops::Range;

use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, Register};
use xenora_loader::dbt::{DbtEngine, DbtMetrics};
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};
use xenora_loader::pe::ParsedPe;

pub use crate::cpu_faults::{
    AVX2_ISSUE, FAULTS, FORMS, Fault, Form, PUSHF_ISSUE, check_fault, check_form,
};
use crate::cpu_oracle::{self, Inputs, OUTPUTS, Outputs, UNWRITTEN};
use crate::record::{Failure, FailureClass, Record, digest};

pub const GUEST: &[u8] = include_bytes!("../../../fixtures/pe/acceptance-cpu/acceptance-cpu.exe");
const FIXTURE: &str = "fixtures/pe/acceptance-cpu/acceptance-cpu.exe";
const LIMITATIONS: &str = "Freestanding guest entered directly; no imports, threads or exceptions. \
     Expected values are host-computed, not compared with x86 hardware.";

const SENTINEL: u64 = 0x5000_0000;
const INPUT: u64 = 0x6000_0000;
pub(crate) const OUTPUT: u64 = 0x6000_1000;
const PAGE: usize = 0x1000;
const STACK: u64 = 0x7000_0000;
const STACK_LEN: usize = 0x1_0000;
/// RSP on entry: 8 below a 16-byte boundary, as after a Win64 CALL.
const ENTRY_RSP: u64 = STACK + STACK_LEN as u64 - 0x108;
const BUDGET: usize = 5_000_000;
const DBT_BYTES: usize = 4 * 1024 * 1024;
/// Unmapped address read by the fault workload.
pub(crate) const MISSING: u64 = 0x0000_1234_0000_0000;

/// The workloads, in dispatch order.
pub const WORKLOADS: [&str; 9] = [
    "integer",
    "branches",
    "calls",
    "addressing",
    "scalar-float",
    "sse2",
    "avx2",
    "fma",
    "state",
];

/// Win64 nonvolatile general registers other than RSP.
const NONVOLATILE: [Register; 8] = [
    Register::Rbx,
    Register::Rbp,
    Register::Rsi,
    Register::Rdi,
    Register::R12,
    Register::R13,
    Register::R14,
    Register::R15,
];

/// The deterministic input sets: edge values, then three seeded sets.
pub fn input_sets() -> Vec<(&'static str, Inputs)> {
    let edges: Inputs = [
        u64::MAX,
        1 << 63,
        0x7fff_ffff_ffff_ffff,
        1,
        0,
        0x8000_0000,
        0x7fff_ffff,
        0xffff_ffff,
        u64::MAX,
        1,
        0x0123_4567_89ab_cdef,
        0x8080_8080_8080_8080,
        0x7f7f_7f7f_7f7f_7f7f,
        0x0001_0002_0003_0004,
        0xff,
        0x100,
    ];
    let mut sets = vec![("edges", edges)];
    for (name, seed) in [
        ("seed-1", 0x5831_0000_0001u64),
        ("seed-2", 0x5831_0000_0002),
        ("seed-3", 0x5831_0000_0003),
    ] {
        // SplitMix64, so a set is reproducible from its seed alone.
        let mut state = seed;
        sets.push((
            name,
            std::array::from_fn(|_| {
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            }),
        ));
    }
    sets
}

/// A loaded guest ready to enter one workload.
pub struct Machine {
    pub cpu: CpuState,
    pub memory: GuestMemory,
    /// Sections whose final bytes are compared between engines.
    pub(crate) image: Vec<Range<u64>>,
}

impl Machine {
    /// Map the image, stack and buffers for dispatch identifier `id`.
    pub fn new(id: u64, input: &Inputs) -> Result<Self, String> {
        let pe = ParsedPe::parse(GUEST).map_err(|error| format!("parse: {error}"))?;
        let loaded = pe
            .load_into_memory(GUEST)
            .map_err(|error| format!("map: {error}"))?;
        let base = loaded.pe.image_base;
        let image = loaded
            .pe
            .sections
            .iter()
            .filter(|section| section.permissions.read)
            .map(|section| {
                let start = base + u64::from(section.virtual_address);
                start..start + u64::from(section.virtual_size)
            })
            .collect();
        let mut memory = loaded.memory;
        let mut map = |base: u64, permissions, bytes: &[u8]| {
            memory
                .map_region_with_data(base, bytes.len(), permissions, bytes)
                .map_err(|error| format!("map {base:#x}: {error}"))
        };
        // HLT at the return address ends the workload.
        let mut halt = [0u8; PAGE];
        halt[0] = 0xf4;
        map(SENTINEL, MemoryPermissions::READ_EXECUTE, &halt)?;
        let mut page = [0u8; PAGE];
        for (chunk, word) in page.as_chunks_mut::<8>().0.iter_mut().zip(input) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        map(INPUT, MemoryPermissions::READ_WRITE, &page)?;
        map(
            OUTPUT,
            MemoryPermissions::READ_WRITE,
            &[UNWRITTEN as u8; PAGE],
        )?;
        let mut stack = vec![0u8; STACK_LEN];
        let return_slot = (ENTRY_RSP - STACK) as usize;
        stack[return_slot..return_slot + 8].copy_from_slice(&SENTINEL.to_le_bytes());
        map(STACK, MemoryPermissions::READ_WRITE, &stack)?;

        let mut cpu = CpuState::new(loaded.entry_point, ENTRY_RSP);
        for (n, register) in NONVOLATILE.into_iter().enumerate() {
            cpu.set(register, preserved(n));
        }
        for (n, xmm) in cpu.xmm.iter_mut().enumerate().skip(6) {
            *xmm = preserved_xmm(n);
        }
        cpu.set(Register::Rcx, id);
        cpu.set(Register::Rdx, INPUT);
        cpu.set(Register::R8, OUTPUT);
        Ok(Self { cpu, memory, image })
    }

    pub fn outputs(&self) -> Result<Outputs, MemoryError> {
        let mut out = [0; OUTPUTS];
        for (n, word) in out.iter_mut().enumerate() {
            *word = self.memory.read_u64(OUTPUT + 8 * n as u64)?;
        }
        Ok(out)
    }

    /// Every byte the guest could have changed, in a fixed order.
    fn snapshot(&self) -> Result<Vec<u8>, MemoryError> {
        let mut bytes = Vec::new();
        let mut read = |start: u64, length: usize| -> Result<(), MemoryError> {
            let at = bytes.len();
            bytes.resize(at + length, 0);
            self.memory.read_bytes(start, &mut bytes[at..])
        };
        read(INPUT, PAGE)?;
        read(OUTPUT, PAGE)?;
        read(STACK, STACK_LEN)?;
        for range in &self.image {
            read(range.start, (range.end - range.start) as usize)?;
        }
        Ok(bytes)
    }
}

fn preserved(n: usize) -> u64 {
    0xc0de_0000_0000_0000 | ((n as u64 + 1) * 0x0101_0101)
}

fn preserved_xmm(n: usize) -> u128 {
    0xfeed_face_cafe_beef_0000_0000_0000_0000 | n as u128
}

/// One execution engine configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Interpreter,
    DbtCold,
    DbtWarm,
    DbtUnlinked,
}

impl Engine {
    pub const ALL: [Self; 4] = [
        Self::Interpreter,
        Self::DbtCold,
        Self::DbtWarm,
        Self::DbtUnlinked,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Interpreter => "interpreter",
            Self::DbtCold => "dbt-cold",
            Self::DbtWarm => "dbt-warm",
            Self::DbtUnlinked => "dbt-unlinked",
        }
    }
}

/// The final state of one run.
pub struct Run {
    pub result: ExecutionResult,
    pub machine: Machine,
    /// Counters of this run alone, for the DBT engines.
    pub metrics: Option<DbtMetrics>,
}

/// Run one workload on one engine.
pub fn execute(engine: Engine, id: u64, input: &Inputs) -> Result<Run, String> {
    let mut machine = Machine::new(id, input)?;
    let new_dbt = || DbtEngine::new(DBT_BYTES).map_err(|error| format!("dbt: {error}"));
    let (result, metrics) = match engine {
        Engine::Interpreter => (
            Interpreter::new(machine.cpu.clone(), &mut machine.memory, BUDGET).run(),
            None,
        ),
        Engine::DbtCold | Engine::DbtUnlinked => {
            let mut dbt = new_dbt()?;
            dbt.set_block_linking(engine == Engine::DbtCold);
            let result = dbt.run(&mut machine.cpu.clone(), &mut machine.memory, BUDGET);
            (result, Some(dbt.metrics))
        }
        Engine::DbtWarm => {
            let mut dbt = new_dbt()?;
            let mut first = Machine::new(id, input)?;
            dbt.run(&mut first.cpu.clone(), &mut first.memory, BUDGET);
            let cold = dbt.metrics;
            let result = dbt.run(&mut machine.cpu.clone(), &mut machine.memory, BUDGET);
            let mut warm = dbt.metrics;
            warm.blocks_compiled -= cold.blocks_compiled;
            warm.cache_hits -= cold.cache_hits;
            warm.cache_misses -= cold.cache_misses;
            warm.blocks_invalidated -= cold.blocks_invalidated;
            warm.native_bytes_emitted -= cold.native_bytes_emitted;
            warm.dbt_dispatches -= cold.dbt_dispatches;
            warm.instructions_executed -= cold.instructions_executed;
            warm.interpreter_fallbacks -= cold.interpreter_fallbacks;
            warm.service_calls -= cold.service_calls;
            (result, Some(warm))
        }
    };
    Ok(Run {
        result,
        machine,
        metrics,
    })
}

/// The bytes at the final RIP, to identify an instruction that stopped a run.
pub(crate) fn opcode_at(machine: &Machine, rip: u64) -> String {
    let bytes: Vec<String> = (0..8)
        .map_while(|n| machine.memory.fetch_instruction_byte(rip + n).ok())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    bytes.join(" ")
}

fn stop_failure(run: &Run) -> Failure {
    let rip = run.result.final_state.rip;
    let class = match run.result.exit_reason {
        ExitReason::IllegalInstruction(_) => FailureClass::UnsupportedInstruction,
        _ => FailureClass::WrongResult,
    };
    Failure::new(
        class,
        format!(
            "stopped with {:?} at {rip:#x}, bytes {}",
            run.result.exit_reason,
            opcode_at(&run.machine, rip)
        ),
    )
}

/// Win64 state a callee must return unchanged.
fn preservation_failure(state: &CpuState) -> Option<Failure> {
    let wrong = |what: String| Some(Failure::new(FailureClass::WrongResult, what));
    if state.get(Register::Rsp) != ENTRY_RSP + 8 {
        return wrong(format!("RSP returned as {:#x}", state.get(Register::Rsp)));
    }
    for (n, register) in NONVOLATILE.into_iter().enumerate() {
        if state.get(register) != preserved(n) {
            return wrong(format!("{register:?} not preserved"));
        }
    }
    if let Some(n) = (6..16).find(|&n| state.xmm[n] != preserved_xmm(n)) {
        return wrong(format!("XMM{n} not preserved"));
    }
    // Control and mask bits only; the low six bits are sticky status flags.
    if state.mxcsr.0 & !0x3f != 0x1f80 {
        return wrong(format!("MXCSR control returned as {:#x}", state.mxcsr.0));
    }
    state
        .df
        .then(|| Failure::new(FailureClass::WrongResult, "direction flag left set"))
}

pub(crate) fn output_difference(actual: &Outputs, expected: &Outputs) -> Option<Failure> {
    let differing: Vec<usize> = (0..OUTPUTS).filter(|&n| actual[n] != expected[n]).collect();
    let &first = differing.first()?;
    Some(Failure::new(
        FailureClass::WrongResult,
        format!(
            "out[{first}] = {:#018x}, expected {:#018x}; differing words {differing:?}",
            actual[first], expected[first]
        ),
    ))
}

/// Where a run differs from the interpreter run of the same case.
pub(crate) fn divergence(reference: &Run, run: &Run) -> Option<Failure> {
    let diverged = |what: String| Some(Failure::new(FailureClass::Divergence, what));
    let (a, b) = (&reference.result, &run.result);
    if a.exit_reason != b.exit_reason {
        return diverged(format!("exit {:?} vs {:?}", b.exit_reason, a.exit_reason));
    }
    if a.instructions_executed != b.instructions_executed {
        return diverged(format!(
            "retired {} instructions vs {}",
            b.instructions_executed, a.instructions_executed
        ));
    }
    if a.final_state != b.final_state {
        return diverged(format!(
            "CPU state differs: rip {:#x} vs {:#x}, flags {:?} vs {:?}, gpr {} xmm {} ymm-high {}",
            b.final_state.rip,
            a.final_state.rip,
            b.final_state.flags,
            a.final_state.flags,
            a.final_state.gpr != b.final_state.gpr,
            a.final_state.xmm != b.final_state.xmm,
            a.final_state.ymm_high != b.final_state.ymm_high,
        ));
    }
    match (reference.machine.snapshot(), run.machine.snapshot()) {
        (Ok(a), Ok(b)) if a == b => None,
        (Ok(_), Ok(_)) => diverged("guest memory differs".into()),
        (a, b) => diverged(format!("unreadable memory: {:?} {:?}", a.err(), b.err())),
    }
}

pub(crate) fn record(case: String, engine: Engine, expected: String) -> Record {
    Record {
        milestone: "V1",
        fixture: FIXTURE.into(),
        case,
        engine: engine.name().into(),
        runtime: "direct Win64 entry, default MXCSR".into(),
        gpu_backend: "none",
        expected,
        actual: String::new(),
        cleanup: "guest memory and code cache owned by the run".into(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

pub(crate) fn describe(run: &Run) -> String {
    let outputs = run
        .machine
        .outputs()
        .map(|out| digest(&out.map(u64::to_le_bytes).concat()))
        .unwrap_or_else(|error| error.to_string());
    let mut text = format!(
        "{:?} after {} instructions, outputs {outputs}",
        run.result.exit_reason, run.result.instructions_executed
    );
    if let Some(m) = run.metrics {
        text.push_str(&format!(
            ", blocks {} hits {} fallbacks {}",
            m.blocks_compiled, m.cache_hits, m.interpreter_fallbacks
        ));
    }
    text
}

/// Check one workload and input set on every engine against `expected`.
pub fn check_workload(id: u64, set: &str, input: &Inputs, expected: &Outputs) -> Vec<Record> {
    let case = format!("{}/{set}", WORKLOADS[id as usize]);
    check_case(id, &case, input, expected)
}

pub(crate) fn check_case(id: u64, case: &str, input: &Inputs, expected: &Outputs) -> Vec<Record> {
    let summary = format!(
        "Halt, outputs {}, Win64 nonvolatiles preserved",
        digest(&expected.map(u64::to_le_bytes).concat())
    );
    let mut reference: Option<Run> = None;
    Engine::ALL
        .into_iter()
        .map(|engine| {
            let mut record = record(case.to_string(), engine, summary.clone());
            let run = match execute(engine, id, input) {
                Ok(run) => run,
                Err(error) => {
                    record.failure = Some(Failure::new(FailureClass::Setup, error));
                    return record;
                }
            };
            record.actual = describe(&run);
            record.failure = if run.result.exit_reason != ExitReason::Halt {
                Some(stop_failure(&run))
            } else {
                match run.machine.outputs() {
                    Ok(actual) => output_difference(&actual, expected)
                        .or_else(|| preservation_failure(&run.result.final_state)),
                    Err(error) => Some(Failure::new(FailureClass::Setup, error.to_string())),
                }
            };
            if engine == Engine::Interpreter {
                reference = Some(run);
            } else {
                if record.failure.is_none() {
                    record.failure = match &reference {
                        Some(reference) => divergence(reference, &run),
                        None => Some(Failure::new(FailureClass::Setup, "no interpreter run")),
                    };
                }
                // A warm run that translated again was not warm.
                if record.failure.is_none()
                    && engine == Engine::DbtWarm
                    && run.metrics.is_some_and(|m| m.blocks_compiled != 0)
                {
                    record.failure = Some(Failure::new(
                        FailureClass::WrongResult,
                        "warm run recompiled blocks",
                    ));
                }
            }
            record
        })
        .collect()
}

/// The whole V1 suite: every workload over every input set, then the faults
/// and the tracked forms.
pub fn run_v1() -> Vec<Record> {
    let sets = input_sets();
    let mut records = Vec::new();
    for id in 0..WORKLOADS.len() as u64 {
        for (set, input) in &sets {
            records.extend(check_workload(
                id,
                set,
                input,
                &cpu_oracle::expected(id, input),
            ));
        }
    }
    for fault in &FAULTS {
        records.extend(check_fault(fault));
    }
    for form in &FORMS {
        for (set, input) in form.input_sets() {
            records.extend(check_form(form, set, &input));
        }
    }
    records
}
