// SPDX-License-Identifier: GPL-3.0-or-later

//! Legacy SSE reciprocal and reciprocal-square-root approximations.
//!
//! The bytes below are the LLVM encodings of the named instructions for
//! Apple's x86-64 target. Intel defines these results by a relative-error
//! bound rather than a bit pattern, so the finite cases check that bound and
//! the special cases check the bit patterns stated by the instruction pages.

use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, Mxcsr, RFlags};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};
use xenora_loader::x86_decode::decode;

const ENTRY: u64 = 0x1000;
const DATA: u64 = 0x2000;
const OPERAND: u64 = DATA + 32;

const RCPPS_REG: &[u8] = &[0x41, 0x0f, 0x53, 0xd9];
const RCPSS_REG: &[u8] = &[0xf3, 0x41, 0x0f, 0x53, 0xd9];
const RSQRTPS_REG: &[u8] = &[0x41, 0x0f, 0x52, 0xd9];
const RSQRTSS_REG: &[u8] = &[0xf3, 0x41, 0x0f, 0x52, 0xd9];
const RCPPS_MEM: &[u8] = &[0x0f, 0x53, 0x5c, 0xbe, 0x10];
const RCPSS_MEM: &[u8] = &[0xf3, 0x0f, 0x53, 0x5c, 0xbe, 0x10];

const POSITIVE_INFINITY: u32 = 0x7F80_0000;
const NEGATIVE_INFINITY: u32 = 0xFF80_0000;
const INDEFINITE: u32 = 0xFFC0_0000;
const RELATIVE_ERROR_BOUND: f32 = 1.5 * (1.0 / 4096.0);

fn vector(words: [u32; 4]) -> u128 {
    let mut bytes = [0; 16];
    for (index, word) in words.iter().enumerate() {
        bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    u128::from_le_bytes(bytes)
}

fn words(value: u128) -> [u32; 4] {
    let bytes = value.to_le_bytes();
    std::array::from_fn(|index| {
        u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
    })
}

fn cpu_with(source: u128, destination: u128, mxcsr: u32) -> CpuState {
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.gpr[6] = DATA;
    cpu.gpr[7] = 4;
    cpu.xmm[3] = destination;
    cpu.xmm[9] = source;
    cpu.mxcsr = Mxcsr(mxcsr);
    cpu.flags = RFlags::default();
    cpu
}

fn memory(code: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(DATA, 0x100, MemoryPermissions::READ_WRITE, &[0xEE; 0x100])
        .unwrap();
    memory
}

fn run_both(code: &[u8], source: u128, destination: u128, mxcsr: u32) -> [CpuState; 2] {
    let insn = decode(ENTRY, |address| {
        code.get((address - ENTRY) as usize).copied().ok_or(())
    })
    .unwrap_or_else(|error| panic!("decode failed for {code:02x?}: {error:?}"));
    let interpreted = Interpreter::new(cpu_with(source, destination, mxcsr), &mut memory(code), 1)
        .run()
        .final_state;
    let translated = DbtEngine::new(256 * 1024)
        .unwrap()
        .run(
            &mut cpu_with(source, destination, mxcsr),
            &mut memory(code),
            1,
        )
        .final_state;
    assert_eq!(interpreted, translated, "engines disagree for {code:02x?}");
    assert_eq!(insn.reg.index, 3);
    [interpreted, translated]
}

fn assert_close(actual: u32, expected: f32, name: &str) {
    let value = f32::from_bits(actual);
    if expected.is_infinite() || expected == 0.0 || expected.is_nan() {
        assert_eq!(actual, expected.to_bits(), "{name}");
        return;
    }
    let relative = ((value - expected) / expected).abs();
    assert!(
        relative <= RELATIVE_ERROR_BOUND,
        "{name}: {value:?} differs from {expected:?} by {relative}"
    );
}

#[test]
fn reciprocal_forms_match_the_published_error_bound_in_both_engines() {
    // Every exception is unmasked and rounding is upward. Neither approximation
    // may raise a SIMD exception or consult MXCSR rounding.
    let mxcsr = 0x6000;
    let source_words = [3.0_f32, 5.0, 7.0, -9.0].map(f32::to_bits);
    let destination = vector([0xDEAD_BEEF, 0xBAAD_F00D, 0x1234_5678, 0x8765_4321]);

    for state in run_both(RCPPS_REG, vector(source_words), destination, mxcsr) {
        for (index, want) in [1.0 / 3.0, 1.0 / 5.0, 1.0 / 7.0, -1.0 / 9.0]
            .into_iter()
            .enumerate()
        {
            assert_close(words(state.xmm[3])[index], want, "rcpps lane");
        }
        assert_eq!(state.mxcsr.0, mxcsr);
    }

    for state in run_both(RCPSS_REG, vector(source_words), destination, mxcsr) {
        let result = words(state.xmm[3]);
        assert_close(result[0], 1.0 / 3.0, "rcpss low lane");
        assert_eq!(
            result[1..],
            words(destination)[1..],
            "rcpss must keep the high lanes"
        );
        assert_eq!(state.mxcsr.0, mxcsr);
    }

    for state in run_both(
        RSQRTPS_REG,
        vector([1.0_f32, 4.0, 16.0, 64.0].map(f32::to_bits)),
        0,
        mxcsr,
    ) {
        for (index, want) in [1.0_f32, 0.5, 0.25, 0.125].into_iter().enumerate() {
            assert_close(words(state.xmm[3])[index], want, "rsqrtps lane");
        }
        assert_eq!(state.mxcsr.0, mxcsr);
    }

    for state in run_both(
        RSQRTSS_REG,
        vector([9.0_f32, 0.0, 0.0, 0.0].map(f32::to_bits)),
        destination,
        mxcsr,
    ) {
        let result = words(state.xmm[3]);
        assert_close(result[0], 1.0 / 3.0, "rsqrtss low lane");
        assert_eq!(
            result[1..],
            words(destination)[1..],
            "rsqrtss must keep the high lanes"
        );
        assert_eq!(state.mxcsr.0, mxcsr);
    }
}

#[test]
fn reciprocal_special_values_follow_the_instruction_pages() {
    let cases = [
        // RCPSS: zero and denormal inputs take the source sign to infinity;
        // NaNs are quieted.
        (RCPSS_REG, 0.0_f32.to_bits(), POSITIVE_INFINITY),
        (RCPSS_REG, (-0.0_f32).to_bits(), NEGATIVE_INFINITY),
        (RCPSS_REG, 1, POSITIVE_INFINITY),
        (RCPSS_REG, 0x807F_FFFF, NEGATIVE_INFINITY),
        (RCPSS_REG, 0x7F80_0001, 0x7FC0_0001),
        (RCPSS_REG, 0x7FC1_2345, 0x7FC1_2345),
        // RSQRTSS: negative finite values produce the indefinite encoding.
        (RSQRTSS_REG, 0.0_f32.to_bits(), POSITIVE_INFINITY),
        (RSQRTSS_REG, (-0.0_f32).to_bits(), NEGATIVE_INFINITY),
        (RSQRTSS_REG, 1, POSITIVE_INFINITY),
        (RSQRTSS_REG, (-1.0_f32).to_bits(), INDEFINITE),
        (RSQRTSS_REG, 0xFF80_0000, INDEFINITE),
        (RSQRTSS_REG, 0x7F80_0001, 0x7FC0_0001),
    ];
    for (code, source, expected) in cases {
        for state in run_both(code, vector([source, 0, 0, 0]), 0, 0) {
            assert_eq!(words(state.xmm[3])[0], expected, "{code:02x?} {source:#x}");
            assert_eq!(state.mxcsr.0, 0, "no SIMD exception may be raised");
        }
    }
}

#[test]
fn packed_memory_forms_enforce_alignment_and_scalar_forms_report_bad_addresses() {
    let data = [1.0_f32, 2.0, 3.0, 4.0].map(f32::to_bits);
    for code in [RCPPS_MEM] {
        let mut cpu = cpu_with(0, 0, 0);
        cpu.gpr[6] = DATA + 1;
        let mut memory = memory(code);
        memory
            .write_bytes(
                OPERAND + 1,
                &data
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        let mut before = vec![0; 0x100];
        memory.read_bytes(DATA, &mut before).unwrap();
        for native in [false, true] {
            let result = if native {
                DbtEngine::new(256 * 1024)
                    .unwrap()
                    .run(&mut cpu.clone(), &mut memory, 1)
            } else {
                Interpreter::new(cpu.clone(), &mut memory, 1).run()
            };
            assert_eq!(result.exit_reason, ExitReason::GeneralProtection);
            assert_eq!(result.final_state, cpu);
            let mut after = vec![0; 0x100];
            memory.read_bytes(DATA, &mut after).unwrap();
            assert_eq!(after, before);
        }
    }

    let scalar = RCPSS_MEM;
    let mut cpu = cpu_with(0, 0, 0);
    cpu.gpr[6] = 0x9000;
    for native in [false, true] {
        let result = if native {
            DbtEngine::new(256 * 1024)
                .unwrap()
                .run(&mut cpu.clone(), &mut memory(scalar), 1)
        } else {
            Interpreter::new(cpu.clone(), &mut memory(scalar), 1).run()
        };
        assert_eq!(
            result.exit_reason,
            ExitReason::MemoryFault(MemoryError::UnmappedAddress(0x9020))
        );
    }
}

#[test]
fn unsupported_and_misencoded_forms_are_refused() {
    // Misprefixed legacy forms are not registered. They must not silently
    // execute as the supported scalar or packed legacy forms. VEX.256 RCPPS is
    // deliberately supported now and is covered by
    // `x86_avx::tests::wave54_packed_estimates_and_upper_zeroing`.
    for code in [&[0x66, 0x0F, 0x53, 0xD9][..], &[0xF2, 0x0F, 0x52, 0xD9][..]] {
        let decoded = decode(ENTRY, |address| {
            code.get((address - ENTRY) as usize).copied().ok_or(())
        });
        assert!(decoded.is_err(), "{code:02x?} unexpectedly decoded");
    }
}
