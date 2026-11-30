// SPDX-License-Identifier: GPL-3.0-or-later
#![no_main]

//! Runs arbitrary x86-64 bytes on the interpreter and on the ARM64 DBT from
//! the same guest state and requires the same result from every run: exit
//! reason, retired instruction count, final CPU state and guest memory.
//!
//! Neither engine is the reference. A difference means at least one of them
//! is wrong; the Intel SDM decides which. Agreement says nothing about real
//! hardware.
//!
//! Input layout: byte 0 holds the initial status flags (bits 0-5), DF (bit 6)
//! and whether the code page is writable (bit 7, for self-modifying code).
//! Byte 1 picks where a split run stops and resumes. The next 16 bytes pick
//! the initial value of each general register (RSP excepted): bit 7 clear is
//! a pointer into the data page, bit 7 set is one of [`EDGES`]. The rest is
//! guest code, followed by HLT.

use libfuzzer_sys::fuzz_target;
use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, RFlags, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const PAGE: usize = 0x1000;
const HEADER: usize = 2 + 16;
// `scripts/fuzz.sh` passes `-max_len=4096`.
const MAX_CODE: usize = 4096 - HEADER;
const STACK: u64 = DATA + PAGE as u64 - 0x100;
// Operand values at the width, sign and shift-count boundaries.
const EDGES: [u64; 16] = [
    0,
    1,
    2,
    7,
    0x1f,
    0x3f,
    0x40,
    0x7f,
    0x80,
    0xff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    0x7fff_ffff_ffff_ffff,
    0x8000_0000_0000_0000,
    u64::MAX,
];
const BUDGET: usize = 256;
// The production translation cache size (`startup.rs`).
const JIT_CAPACITY: usize = 1 << 20;

struct Input<'a> {
    flags: u8,
    split: usize,
    registers: &'a [u8],
    code: &'a [u8],
}

impl<'a> Input<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() <= HEADER || data.len() - HEADER > MAX_CODE {
            return None;
        }
        let (header, code) = data.split_at(HEADER);
        Some(Self {
            flags: header[0],
            split: 1 + usize::from(header[1]) % (BUDGET - 1),
            registers: &header[2..],
            code,
        })
    }

    fn memory(&self) -> GuestMemory {
        let mut code = self.code.to_vec();
        code.push(0xf4);
        let permissions = if self.flags & 0x80 != 0 {
            MemoryPermissions::READ_WRITE_EXECUTE
        } else {
            MemoryPermissions::READ_EXECUTE
        };
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(CODE, code.len(), permissions, &code)
            .unwrap();
        // A data page in which every byte differs from its neighbours, so a
        // store to the wrong address is visible.
        let data: Vec<u8> = (0..PAGE)
            .map(|i| (i as u8).wrapping_mul(37) ^ 0x5a)
            .collect();
        memory
            .map_region_with_data(DATA, PAGE, MemoryPermissions::READ_WRITE, &data)
            .unwrap();
        memory
    }

    fn cpu(&self) -> CpuState {
        let mut cpu = CpuState::new(CODE, STACK);
        // A pointer keeps memory operands built from the register inside the
        // data page; an edge value exercises arithmetic boundaries.
        for (register, &choice) in cpu.gpr.iter_mut().zip(self.registers) {
            *register = if choice & 0x80 == 0 {
                DATA + u64::from(choice) * 0x20
            } else {
                EDGES[usize::from(choice & 0x0f)]
            };
        }
        cpu.set(Register::Rsp, STACK);
        cpu.xmm = std::array::from_fn(|i| {
            0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128.rotate_left(i as u32 * 9)
        });
        let f = self.flags;
        cpu.flags = RFlags {
            cf: f & 1 != 0,
            pf: f & 2 != 0,
            af: f & 4 != 0,
            zf: f & 8 != 0,
            sf: f & 16 != 0,
            of: f & 32 != 0,
        };
        cpu.df = f & 64 != 0;
        cpu.fs_base = DATA;
        cpu.gs_base = DATA + 0x800;
        cpu
    }
}

struct Outcome {
    exit: ExitReason,
    retired: usize,
    cpu: CpuState,
    code: Vec<u8>,
    data: Vec<u8>,
}

impl Outcome {
    fn new(retired: usize, result: ExecutionResult, memory: &GuestMemory, code_len: usize) -> Self {
        let mut code = vec![0; code_len + 1];
        memory.read_bytes(CODE, &mut code).unwrap();
        let mut data = vec![0; PAGE];
        memory.read_bytes(DATA, &mut data).unwrap();
        Self {
            exit: result.exit_reason,
            retired,
            cpu: result.final_state,
            code,
            data,
        }
    }

    fn check(&self, engine: &str, reference: &Self, input: &Input) {
        let context = || {
            format!(
                "{engine} vs interpreter, flags {:#04x}, split {}, code {:02x?}",
                input.flags, input.split, input.code
            )
        };
        assert_eq!(self.exit, reference.exit, "exit: {}", context());
        assert_eq!(self.retired, reference.retired, "retired: {}", context());
        assert_eq!(self.cpu, reference.cpu, "state: {}", context());
        if let Some(i) = self
            .data
            .iter()
            .zip(&reference.data)
            .position(|(a, b)| a != b)
        {
            panic!(
                "data byte {:#x}: {:#04x} vs {:#04x}: {}",
                DATA + i as u64,
                self.data[i],
                reference.data[i],
                context()
            );
        }
        if let Some(i) = self
            .code
            .iter()
            .zip(&reference.code)
            .position(|(a, b)| a != b)
        {
            panic!(
                "code byte {:#x}: {:#04x} vs {:#04x}: {}",
                CODE + i as u64,
                self.code[i],
                reference.code[i],
                context()
            );
        }
    }
}

fn interpret(input: &Input, budgets: &[usize]) -> Outcome {
    let mut memory = input.memory();
    let mut cpu = input.cpu();
    let mut retired = 0;
    let mut last = None;
    for &budget in budgets {
        let result = Interpreter::new(cpu, &mut memory, budget).run();
        retired += result.instructions_executed;
        cpu = result.final_state.clone();
        let stop = result.exit_reason != ExitReason::StepLimitExceeded;
        last = Some(result);
        if stop {
            break;
        }
    }
    Outcome::new(retired, last.unwrap(), &memory, input.code.len())
}

fn translate(engine: &mut DbtEngine, input: &Input, budgets: &[usize]) -> Option<Outcome> {
    let mut memory = input.memory();
    let mut cpu = input.cpu();
    let mut retired = 0;
    let mut last = None;
    for &budget in budgets {
        let result = engine.run(&mut cpu, &mut memory, budget);
        // A full translation cache is a known limitation (issue #99), not a
        // disagreement about guest semantics.
        if result.exit_reason == ExitReason::JitCacheExhausted {
            return None;
        }
        retired += result.instructions_executed;
        cpu = result.final_state.clone();
        let stop = result.exit_reason != ExitReason::StepLimitExceeded;
        last = Some(result);
        if stop {
            break;
        }
    }
    Some(Outcome::new(
        retired,
        last.unwrap(),
        &memory,
        input.code.len(),
    ))
}

fuzz_target!(|data: &[u8]| {
    let Some(input) = Input::parse(data) else {
        return;
    };
    let whole = [BUDGET];
    let split = [input.split, BUDGET - input.split];
    let reference = interpret(&input, &whole);
    interpret(&input, &split).check("interpreter (split)", &reference, &input);

    // The DBT dispatches guest services only through registered imports and
    // refuses a raw SYSCALL before running it (`dbt::is_translatable`). The
    // interpreter retires it and exits. So the DBT must stop where the
    // interpreter stood just before that instruction.
    let reference = if let ExitReason::Syscall(_) = reference.exit {
        let mut before = interpret(&input, &[reference.retired - 1]);
        before.exit = ExitReason::IllegalInstruction(0x05);
        before
    } else {
        reference
    };

    let mut engine = DbtEngine::new(JIT_CAPACITY).unwrap();
    for engine_name in ["DBT (cold)", "DBT (warm)"] {
        if let Some(outcome) = translate(&mut engine, &input, &whole) {
            outcome.check(engine_name, &reference, &input);
        }
    }
    let mut engine = DbtEngine::new(JIT_CAPACITY).unwrap();
    if let Some(outcome) = translate(&mut engine, &input, &split) {
        outcome.check("DBT (split)", &reference, &input);
    }
});
