// SPDX-License-Identifier: GPL-3.0-or-later

//! V1 cases that must stop: controlled faults, and instruction forms tracked
//! as blocked until they execute.

use xenora_loader::cpu::ExitReason;
use xenora_loader::memory::MemoryError;

use crate::cpu::{
    Engine, MISSING, OUTPUT, Run, check_case, describe, divergence, execute, opcode_at,
    output_difference, record,
};
use crate::cpu_oracle::{self, Inputs, OUTPUTS, UNWRITTEN};
use crate::record::{Blocker, Failure, FailureClass, Record};

/// A controlled fault and the classification the architecture requires.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    pub id: u64,
    pub name: &'static str,
    /// Architectural expectation, in words.
    pub expected: &'static str,
    /// Leading bytes of the faulting instruction, or empty for a failed fetch.
    opcode: &'static [u8],
}

pub const FAULTS: [Fault; 6] = [
    Fault {
        id: 100,
        name: "unmapped-read",
        expected: "page fault: unmapped address, at the load",
        opcode: &[0x48, 0x8b],
    },
    Fault {
        id: 101,
        name: "readonly-write",
        expected: "page fault: write denied on .rdata, at the store",
        opcode: &[0x48, 0xc7],
    },
    Fault {
        id: 102,
        name: "execute-data",
        expected: "page fault: execute denied, RIP at the data target",
        opcode: &[],
    },
    Fault {
        id: 103,
        name: "divide-by-zero",
        expected: "#DE at the DIV",
        opcode: &[0x48, 0xf7],
    },
    Fault {
        id: 104,
        name: "misaligned-movaps",
        expected: "#GP at the MOVAPS",
        opcode: &[0x0f, 0x28],
    },
    Fault {
        id: 105,
        name: "invalid-opcode",
        expected: "#UD at the UD2",
        opcode: &[0x0f, 0x0b],
    },
];

fn fault_failure(fault: &Fault, run: &Run) -> Option<Failure> {
    let wrong = |what: String| Some(Failure::new(FailureClass::WrongResult, what));
    let rip = run.result.final_state.rip;
    let classified = match (fault.id, run.result.exit_reason) {
        (100, ExitReason::MemoryFault(MemoryError::UnmappedAddress(address))) => address == MISSING,
        (101, ExitReason::MemoryFault(MemoryError::PermissionViolation { address, required })) => {
            required == "write" && run.machine.image.iter().any(|r| r.contains(&address))
        }
        (102, ExitReason::MemoryFault(MemoryError::PermissionViolation { address, required })) => {
            required == "execute" && address == OUTPUT + 64 && rip == address
        }
        (103, ExitReason::DivideError) => true,
        (104, ExitReason::GeneralProtection) => true,
        (105, ExitReason::IllegalInstruction(_)) => true,
        _ => false,
    };
    if !classified {
        return wrong(format!(
            "classified as {:?} at {rip:#x}, bytes {}",
            run.result.exit_reason,
            opcode_at(&run.machine, rip)
        ));
    }
    for (n, &byte) in fault.opcode.iter().enumerate() {
        if run.machine.memory.fetch_instruction_byte(rip + n as u64) != Ok(byte) {
            return wrong(format!(
                "RIP {rip:#x} is not the faulting instruction: bytes {}",
                opcode_at(&run.machine, rip)
            ));
        }
    }
    // Stores before the fault are committed; nothing after it ran.
    let mut expected = [UNWRITTEN; OUTPUTS];
    expected[..4].copy_from_slice(&[0x1111, 0x2222, 0x3333, 0x4444]);
    match run.machine.outputs() {
        Ok(actual) => output_difference(&actual, &expected),
        Err(error) => Some(Failure::new(FailureClass::Setup, error.to_string())),
    }
}

/// Check one controlled fault on every engine.
pub fn check_fault(fault: &Fault) -> Vec<Record> {
    let mut input = [0; 16];
    input[0] = MISSING;
    let mut reference: Option<Run> = None;
    Engine::ALL
        .into_iter()
        .map(|engine| {
            let mut record = record(
                format!("fault/{}", fault.name),
                engine,
                fault.expected.into(),
            );
            let run = match execute(engine, fault.id, &input) {
                Ok(run) => run,
                Err(error) => {
                    record.failure = Some(Failure::new(FailureClass::Setup, error));
                    return record;
                }
            };
            record.actual = describe(&run);
            record.failure = fault_failure(fault, &run);
            if engine == Engine::Interpreter {
                reference = Some(run);
            } else if record.failure.is_none() {
                record.failure = reference.as_ref().and_then(|r| divergence(r, &run));
            }
            record
        })
        .collect()
}

const AVX2_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1602";
const PUSHF_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1603";

/// A workload stopped by a missing instruction form.
#[derive(Clone, Copy, Debug)]
pub struct BlockedForm {
    pub id: u64,
    pub name: &'static str,
    pub blocker: Blocker,
}

const fn unsupported(
    id: u64,
    name: &'static str,
    issue: &'static str,
    signature: &'static str,
) -> BlockedForm {
    BlockedForm {
        id,
        name,
        blocker: Blocker {
            issue,
            class: FailureClass::UnsupportedInstruction,
            signature,
        },
    }
}

pub const BLOCKED: [BlockedForm; 6] = [
    unsupported(200, "vex256-logic", AVX2_ISSUE, "bytes c5 fd db d1"),
    unsupported(201, "vpmovzxbw-ymm", AVX2_ISSUE, "bytes c4 e2 7d 30 d0"),
    unsupported(202, "vpmovsxbw-ymm", AVX2_ISSUE, "bytes c4 e2 7d 20 d0"),
    unsupported(203, "vpalignr-ymm", AVX2_ISSUE, "bytes c4 e3 7d 0f d1"),
    unsupported(204, "vpblendw-ymm", AVX2_ISSUE, "bytes c4 e3 7d 0e d1"),
    unsupported(205, "pushfq", PUSHF_ISSUE, "bytes 9c"),
];

/// Run one blocked workload. Its expected result is complete, so the case is
/// verified as soon as the instruction executes.
pub fn check_blocked(form: &BlockedForm, set: &str, input: &Inputs) -> Vec<Record> {
    let expected = cpu_oracle::expected_blocked(form.id, input);
    check_case(form.id, &format!("{}/{set}", form.name), input, &expected)
        .into_iter()
        .map(|mut record| {
            record.blocker = Some(form.blocker);
            record
        })
        .collect()
}
