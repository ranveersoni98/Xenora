// SPDX-License-Identifier: GPL-3.0-or-later

use std::env;
use std::fs;
use std::path::PathBuf;

use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, RFlags, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const CODE: u64 = 0x10000;
const HALT: u64 = 0x11000;
const STACK: u64 = 0x12000;
const DATA: u64 = 0x13000;
const CASE_BYTES: usize = 32;
const JIT_CAPACITY: usize = 64 * 1024;
const RECORD_BYTES: usize = 6 * 8;
const FLAGS_MASK: u64 = 0x8d5;
const LEFT_GUARD: u64 = 0x1122_3344_5566_7788;
const RIGHT_GUARD: u64 = 0x8877_6655_4433_2211;

type Record = [u64; 6];

struct Case {
    name: &'static str,
    result: u64,
    source: u64,
    flags: u64,
}

// AMD64 Architecture Programmer's Manual, Volume 3, #24594, ADC.
// The 32-bit results follow Volume 1, #24592, General-Purpose Registers.
const CASES: [Case; 5] = [
    Case {
        name: "32-bit wrap and zero extension",
        result: 0,
        source: 0,
        flags: 0x055, // CF, PF, AF, ZF
    },
    Case {
        name: "64-bit signed overflow",
        result: 0x8000_0000_0000_0000,
        source: 0,
        flags: 0x894, // OF, SF, AF, PF
    },
    Case {
        name: "64-bit auxiliary carry",
        result: 0x10,
        source: 0,
        flags: 0x010, // AF
    },
    Case {
        name: "32-bit carry clear and source preservation",
        result: 0x7fff_ffff,
        source: 0xdead_beef_0000_0001,
        flags: 0x004, // PF
    },
    Case {
        name: "64-bit carry clear and negative result",
        result: u64::MAX,
        source: 1,
        flags: 0x084, // SF, PF
    },
];

fn arithmetic_flags(flags: RFlags) -> u64 {
    u64::from(flags.cf)
        | (u64::from(flags.pf) << 2)
        | (u64::from(flags.af) << 4)
        | (u64::from(flags.zf) << 6)
        | (u64::from(flags.sf) << 7)
        | (u64::from(flags.of) << 11)
}

#[derive(Clone, Copy)]
enum Engine {
    Interpreter,
    Dbt,
}

fn run_case(code: &[u8], engine: Engine) -> Result<Record, ExitReason> {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(CODE, 4096, MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(HALT, 4096, MemoryPermissions::READ_EXECUTE, &[0xf4])
        .unwrap();
    memory
        .map_region(STACK, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(DATA, 4096, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u64(STACK + 0xff8, HALT).unwrap();
    memory.write_u64(DATA, LEFT_GUARD).unwrap();
    memory.write_u64(DATA + 8, 0xdead_beef_dead_beef).unwrap();
    memory.write_u64(DATA + 16, RIGHT_GUARD).unwrap();

    let mut cpu = CpuState {
        rip: CODE,
        ..CpuState::default()
    };
    cpu.set(Register::Rsp, STACK + 0xff8);
    cpu.set(Register::Rdi, DATA);
    let result = match engine {
        Engine::Interpreter => Interpreter::new(cpu, &mut memory, 16).run(),
        Engine::Dbt => DbtEngine::new(JIT_CAPACITY)
            .expect("native JIT memory")
            .run(&mut cpu, &mut memory, 16),
    };
    if result.exit_reason != ExitReason::Halt {
        return Err(result.exit_reason);
    }
    Ok([
        result.final_state.get(Register::Rax),
        result.final_state.get(Register::Rbx),
        arithmetic_flags(result.final_state.flags),
        memory.read_u64(DATA).unwrap(),
        memory.read_u64(DATA + 8).unwrap(),
        memory.read_u64(DATA + 16).unwrap(),
    ])
}

fn read_qemu_record(raw: &[u8]) -> Record {
    let mut record = std::array::from_fn(|index| {
        let start = index * 8;
        u64::from_le_bytes(raw[start..start + 8].try_into().unwrap())
    });
    record[2] &= FLAGS_MASK;
    record
}

#[test]
#[ignore = "requires native QEMU TCG output produced by scripts/check-cpu-qemu-tcg.sh"]
fn adc_agrees_with_the_manual_in_three_cpu_engines() {
    let artifacts = PathBuf::from(
        env::var_os("XENORA_QEMU_TCG_ARTIFACTS").expect("run scripts/check-cpu-qemu-tcg.sh"),
    );
    let code = fs::read(artifacts.join("adc-cases.bin")).unwrap();
    let qemu_output = fs::read(artifacts.join("qemu-records.bin")).unwrap();
    assert_eq!(code.len(), CASES.len() * CASE_BYTES);
    assert_eq!(qemu_output.len(), CASES.len() * RECORD_BYTES);

    let mut oracle_mismatches = 0;
    let mut qemu_disagreements = 0;
    for (index, case) in CASES.iter().enumerate() {
        let instructions = &code[index * CASE_BYTES..][..CASE_BYTES];
        let qemu = Ok(read_qemu_record(
            &qemu_output[index * RECORD_BYTES..][..RECORD_BYTES],
        ));
        let interpreter = run_case(instructions, Engine::Interpreter);
        let dbt = run_case(instructions, Engine::Dbt);
        let expected = [
            case.result,
            case.source,
            case.flags,
            LEFT_GUARD,
            case.result,
            RIGHT_GUARD,
        ];

        println!("{}: expected={expected:x?}", case.name);
        for (engine, actual) in [
            ("QEMU TCG", qemu),
            ("interpreter", interpreter),
            ("DBT", dbt),
        ] {
            if actual != Ok(expected) {
                oracle_mismatches += 1;
                eprintln!("{}: {engine} vs manual: {actual:x?}", case.name);
            }
        }
        for (engine, actual) in [("interpreter", interpreter), ("DBT", dbt)] {
            if actual != qemu {
                qemu_disagreements += 1;
                eprintln!("{}: {engine} {actual:x?} vs QEMU TCG {qemu:x?}", case.name);
            }
        }
    }
    assert_eq!(
        (oracle_mismatches, qemu_disagreements),
        (0, 0),
        "mismatches against the manual and disagreements against QEMU, respectively"
    );
}
