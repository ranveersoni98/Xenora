// SPDX-License-Identifier: GPL-3.0-or-later

//! Intel SDM, Volume 2, MOVNTDQA and VINSERTI128.
//! <https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html>
//! These tests use explicit operand bytes and expected lanes derived from the
//! instruction descriptions independently of either execution engine.

use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, RFlags, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};

const CODE: u64 = 0x1000;
const DATA: u64 = 0x2000;
const SOURCE: &[u8; 32] = b"0123456789abcdefABCDEFGHIJKLMNOP";
const FIRST_LOW: &[u8; 16] = b"first source low";
const FIRST_HIGH: &[u8; 16] = b"first source hi!";
const SECOND_LOW: &[u8; 16] = b"second src low!!";
const SECOND_HIGH: &[u8; 16] = b"second src high!";
const ZERO: &[u8; 16] = &[0; 16];

const MOV128: &[u8] = &[0xc4, 0xe2, 0x79, 0x2a, 0x16]; // vmovntdqa xmm2,[rsi]
const MOV256: &[u8] = &[0xc4, 0xe2, 0x7d, 0x2a, 0x16]; // vmovntdqa ymm2,[rsi]

#[derive(Debug)]
enum Expected {
    Load(&'static [u8; 16], &'static [u8; 16]),
    Fault(ExitReason),
    Illegal,
}

fn check(code: &[u8], address: u64, bytes: &[u8], expected: Expected) {
    let mut initial = CpuState::new(CODE, 0x4000);
    initial.set(Register::Rsi, address);
    initial.flags = RFlags {
        cf: true,
        zf: true,
        sf: true,
        of: true,
        pf: true,
        af: true,
    };
    initial.xmm[0] = u128::from_le_bytes(*FIRST_LOW);
    initial.ymm_high[0] = u128::from_le_bytes(*FIRST_HIGH);
    initial.xmm[1] = u128::from_le_bytes(*SECOND_LOW);
    initial.ymm_high[1] = u128::from_le_bytes(*SECOND_HIGH);
    initial.xmm[2] = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00;
    initial.ymm_high[2] = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdef;
    for native in [false, true] {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, code)
            .unwrap();
        if !bytes.is_empty() {
            memory
                .map_region_with_data(address, bytes.len(), MemoryPermissions::READ_ONLY, bytes)
                .unwrap();
        }
        let result = if native {
            DbtEngine::new(64 * 1024)
                .unwrap()
                .run(&mut initial.clone(), &mut memory, 1)
        } else {
            Interpreter::new(initial.clone(), &mut memory, 1).run()
        };
        let mut wanted = initial.clone();
        let context = format!("code={code:02x?}, address={address:#x}, DBT={native}");
        match expected {
            Expected::Load(low, high) => {
                wanted.xmm[2] = u128::from_le_bytes(*low);
                wanted.ymm_high[2] = u128::from_le_bytes(*high);
                wanted.rip += code.len() as u64;
                assert_eq!(
                    result.exit_reason,
                    ExitReason::StepLimitExceeded,
                    "{context}"
                );
                assert_eq!(result.instructions_executed, 1, "{context}");
            }
            Expected::Fault(reason) => {
                assert_eq!(result.exit_reason, reason, "{context}");
                assert_eq!(result.instructions_executed, 0, "{context}");
            }
            Expected::Illegal => {
                assert!(
                    matches!(result.exit_reason, ExitReason::IllegalInstruction(_)),
                    "{context}: {:?}",
                    result.exit_reason
                );
                assert_eq!(result.instructions_executed, 0, "{context}");
            }
        }
        assert_eq!(result.final_state, wanted, "{context}");
        if !bytes.is_empty() {
            let mut actual = vec![0; bytes.len()];
            memory.read_bytes(address, &mut actual).unwrap();
            assert_eq!(actual, bytes, "{context}");
        }
    }
}

#[test]
fn vmovntdqa_loads_the_selected_width_with_its_required_alignment() {
    // A 16-byte-aligned but not 32-byte-aligned address separates the widths.
    check(
        MOV128,
        DATA + 16,
        &SOURCE[..16],
        Expected::Load(b"0123456789abcdef", ZERO),
    );
    check(
        MOV256,
        DATA,
        SOURCE,
        Expected::Load(b"0123456789abcdef", b"ABCDEFGHIJKLMNOP"),
    );
    check(
        MOV128,
        DATA + 1,
        SOURCE,
        Expected::Fault(ExitReason::GeneralProtection),
    );
    check(
        MOV256,
        DATA + 16,
        SOURCE,
        Expected::Fault(ExitReason::GeneralProtection),
    );
    check(
        MOV256,
        DATA + 1,
        SOURCE,
        Expected::Fault(ExitReason::GeneralProtection),
    );
}

#[test]
fn vmovntdqa_faults_when_the_selected_width_is_not_mapped() {
    check(
        MOV128,
        DATA,
        &SOURCE[..15],
        Expected::Fault(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            DATA + 15,
        ))),
    );
    check(
        MOV256,
        DATA,
        &SOURCE[..31],
        Expected::Fault(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            DATA + 31,
        ))),
    );
}

#[test]
fn vmovntdqa_requires_memory_for_both_encodings() {
    // The SDM specifies m128 and m256 only. ModRM.mod=11 names a register.
    check(
        &[0xc4, 0xe2, 0x79, 0x2a, 0xd1],
        DATA,
        &[],
        Expected::Illegal,
    );
    check(
        &[0xc4, 0xe2, 0x7d, 0x2a, 0xd1],
        DATA,
        &[],
        Expected::Illegal,
    );
}

#[test]
fn vex_width_and_reserved_source_bits_follow_the_instruction_forms() {
    // MOVNTDQA ignores W, but reserves encoded vvvv=1111 at both lengths.
    check(
        &[0xc4, 0xe2, 0xf9, 0x2a, 0x16],
        DATA,
        &SOURCE[..16],
        Expected::Load(b"0123456789abcdef", ZERO),
    );
    check(
        &[0xc4, 0xe2, 0xfd, 0x2a, 0x16],
        DATA,
        SOURCE,
        Expected::Load(b"0123456789abcdef", b"ABCDEFGHIJKLMNOP"),
    );
    for prefix in [0x71, 0x75] {
        check(
            &[0xc4, 0xe2, prefix, 0x2a, 0x16],
            DATA,
            SOURCE,
            Expected::Illegal,
        );
    }
    // VINSERTI128 requires W0 and L1, even when the source is a register.
    for prefix in [0x79, 0xfd] {
        check(
            &[0xc4, 0xe3, prefix, 0x38, 0xd1, 0],
            DATA,
            &[],
            Expected::Illegal,
        );
    }
}

#[test]
fn vinserti128_accepts_an_xmm_register_and_ignores_its_upper_half() {
    // vinserti128 ymm2,ymm0,xmm1,imm8. Only bit 0 chooses the lane.
    check(
        &[0xc4, 0xe3, 0x7d, 0x38, 0xd1, 0xfe],
        DATA,
        &[],
        Expected::Load(SECOND_LOW, FIRST_HIGH),
    );
    check(
        &[0xc4, 0xe3, 0x7d, 0x38, 0xd1, 0xff],
        DATA,
        &[],
        Expected::Load(FIRST_LOW, SECOND_LOW),
    );
}

#[test]
fn vinserti128_reads_exactly_sixteen_bytes_without_an_alignment_requirement() {
    for address in [DATA, DATA + 1] {
        // vinserti128 ymm2,ymm0,[rsi],imm8. Only 16 bytes are mapped.
        check(
            &[0xc4, 0xe3, 0x7d, 0x38, 0x16, 0x00],
            address,
            &SOURCE[..16],
            Expected::Load(b"0123456789abcdef", FIRST_HIGH),
        );
        check(
            &[0xc4, 0xe3, 0x7d, 0x38, 0x16, 0x01],
            address,
            &SOURCE[..16],
            Expected::Load(FIRST_LOW, b"0123456789abcdef"),
        );
        for immediate in [0, 1] {
            check(
                &[0xc4, 0xe3, 0x7d, 0x38, 0x16, immediate],
                address,
                &SOURCE[..15],
                Expected::Fault(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                    address + 15,
                ))),
            );
        }
    }
}
