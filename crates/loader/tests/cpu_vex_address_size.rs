// SPDX-License-Identifier: GPL-3.0-or-later

//! Original known-answer tests for the ordinary VEX address-size override.
//! Intel SDM Vol. 1, 3.3.7.1, and Vol. 2A, 2.2.1 and 2.3, define the
//! effective address as the zero-extended result of 32-bit address arithmetic
//! in 64-bit mode, before adding an FS/GS base. The opcode layouts and results
//! follow the VMOVDQU, VZEROUPPER and RORX instruction descriptions in Vol. 2.
//! Every address and result is fixed here independently of the production
//! decoder and engines. See https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html.

use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, RFlags, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const ENTRY: u64 = 0x1000;
const DATA: u64 = 0x4000;
const SIZE: usize = 128;
const LOW: u128 = 0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00;
const HIGH: u128 = 0xF0E1_D2C3_B4A5_9687_7869_5A4B_3C2D_1E0F;

type Image = [u8; SIZE];

fn cpu(entry: u64) -> CpuState {
    let mut cpu = CpuState::new(entry, 0);
    cpu.xmm = [HIGH; 16];
    cpu.ymm_high = [LOW; 16];
    cpu.flags = RFlags {
        cf: true,
        pf: true,
        af: true,
        zf: false,
        sf: true,
        of: true,
    };
    cpu
}

fn image() -> Image {
    [0xA5; SIZE]
}

fn vector_at(data: &mut Image, offset: usize) {
    data[offset..offset + 16].copy_from_slice(&LOW.to_le_bytes());
    data[offset + 16..offset + 32].copy_from_slice(&HIGH.to_le_bytes());
}

fn check(
    code: &[u8],
    before: &CpuState,
    after: &CpuState,
    data_address: u64,
    input: &Image,
    output: &Image,
    refused: bool,
) {
    for translated in [false, true] {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                before.rip,
                code.len(),
                MemoryPermissions::READ_EXECUTE,
                code,
            )
            .unwrap();
        memory
            .map_region_with_data(data_address, SIZE, MemoryPermissions::READ_WRITE, input)
            .unwrap();
        let result = if translated {
            DbtEngine::new(64 * 1024)
                .unwrap()
                .run(&mut before.clone(), &mut memory, 1)
        } else {
            Interpreter::new(before.clone(), &mut memory, 1).run()
        };
        let label = format!("translated={translated}, bytes={code:02X?}");
        if refused {
            assert!(
                matches!(result.exit_reason, ExitReason::IllegalInstruction(_)),
                "{label}: {:?}",
                result.exit_reason
            );
        } else {
            assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded, "{label}");
        }
        let mut expected = after.clone();
        if !refused {
            expected.rip += code.len() as u64;
        }
        assert_eq!(result.final_state, expected, "{label}");
        let mut actual = [0; SIZE];
        memory.read_bytes(data_address, &mut actual).unwrap();
        assert_eq!(&actual, output, "{label}");
    }
}

#[test]
fn two_byte_vex_load_and_store_ignore_the_upper_base_bits() {
    let mut before = cpu(ENTRY);
    before.set(Register::Rbx, 0x1234_5678_0000_4020);
    let mut input = image();
    vector_at(&mut input, 32);
    let mut after = before.clone();
    after.xmm[0] = LOW;
    after.ymm_high[0] = 0;
    // VMOVDQU xmm0, xmmword ptr [ebx]. The load clears bits 255:128 of YMM0.
    check(
        &[0x67, 0xC5, 0xFA, 0x6F, 0x03],
        &before,
        &after,
        DATA,
        &input,
        &input,
        false,
    );

    let mut input = image();
    vector_at(&mut input, 32);
    let mut output = input;
    output[32..48].copy_from_slice(&HIGH.to_le_bytes());
    // VMOVDQU xmmword ptr [ebx], xmm0. The store changes exactly 16 bytes.
    check(
        &[0x67, 0xC5, 0xFA, 0x7F, 0x03],
        &before,
        &before,
        DATA,
        &input,
        &output,
        false,
    );
}

#[test]
fn the_original_vmovups_witness_uses_esi() {
    let mut before = cpu(ENTRY);
    before.set(Register::Rsi, 0x1234_5678_0000_4020);
    let mut input = image();
    vector_at(&mut input, 32);
    let mut after = before.clone();
    after.xmm[2] = LOW;
    after.ymm_high[2] = HIGH;
    // VMOVUPS ymm2, ymmword ptr [esi], the original #2377 witness.
    check(
        &[0x67, 0xC5, 0xFC, 0x10, 0x16],
        &before,
        &after,
        DATA,
        &input,
        &input,
        false,
    );
}

#[test]
fn three_byte_vex_sib_wraps_base_index_and_signed_displacement() {
    let mut before = cpu(ENTRY);
    before.set(Register::R13, 0x1234_5678_FFFF_F000);
    before.set(Register::R10, 0x5678_1234_0000_1404);
    let mut input = image();
    vector_at(&mut input, 0);
    let mut after = before.clone();
    after.xmm[0] = LOW;
    after.ymm_high[0] = HIGH;
    // VMOVDQU ymm0, ymmword ptr [r13d+r10d*4-16]: 0xfffff000 + 0x5010
    // - 0x10 wraps to 0x4000. VEX.X and VEX.B extend the SIB registers.
    check(
        &[0x67, 0xC4, 0x81, 0x7E, 0x6F, 0x44, 0x95, 0xF0],
        &before,
        &after,
        DATA,
        &input,
        &input,
        false,
    );

    let mut output = input;
    output[32..48].copy_from_slice(&HIGH.to_le_bytes());
    output[48..64].copy_from_slice(&LOW.to_le_bytes());
    // VMOVDQU ymmword ptr [r13d+r10d*4+16], ymm0: the destination is 0x4020.
    check(
        &[0x67, 0xC4, 0x81, 0x7E, 0x7F, 0x44, 0x95, 0x10],
        &before,
        &before,
        DATA,
        &input,
        &output,
        false,
    );
}

#[test]
fn no_base_sib_zero_extends_disp32() {
    let before = cpu(ENTRY);
    let mut input = image();
    vector_at(&mut input, 0);
    let mut after = before.clone();
    after.xmm[0] = LOW;
    after.ymm_high[0] = 0;
    // VMOVDQU xmm0, xmmword ptr [0xffffff80]. The ModRM/SIB form has no
    // base or index and distinguishes zero-extension from sign-extension.
    check(
        &[0x67, 0xC5, 0xFA, 0x6F, 0x04, 0x25, 0x80, 0xFF, 0xFF, 0xFF],
        &before,
        &after,
        0xFFFF_FF80,
        &input,
        &input,
        false,
    );
}

#[test]
fn eip_relative_uses_end_of_instruction_and_zero_extends() {
    let before = cpu(0x1_0000_1000);
    let mut input = image();
    vector_at(&mut input, 0);
    let mut after = before.clone();
    after.xmm[0] = LOW;
    after.ymm_high[0] = 0;
    // VMOVDQU xmm0, xmmword ptr [eip+0x2ff7]. EIP after 9 bytes is
    // 0x1009 even though RIP is above 4 GiB. The target is 0x4000.
    check(
        &[0x67, 0xC5, 0xFA, 0x6F, 0x05, 0xF7, 0x2F, 0x00, 0x00],
        &before,
        &after,
        DATA,
        &input,
        &input,
        false,
    );

    let mut after = before.clone();
    after.set(Register::Rax, 0x0099_AABB_CCDD_EEFF);
    // RORX rax, qword ptr [eip+0x2ff5], 8. The immediate belongs to the
    // eleven-byte instruction, so EIP is 0x100b before adding 0x2ff5.
    check(
        &[0x67, 0xC4, 0xE3, 0xFB, 0xF0, 0x05, 0xF5, 0x2F, 0, 0, 8],
        &before,
        &after,
        DATA,
        &input,
        &input,
        false,
    );
}

#[test]
fn fs_and_gs_bases_are_added_after_addr32_arithmetic() {
    let mut input = image();
    vector_at(&mut input, 32);
    for (prefixes, segment, other_segment) in [
        ([0x64, 0x67], 0x1_0000_2000, 0x2_0000_2000),
        ([0x67, 0x65], 0x3_0000_2000, 0x4_0000_2000),
    ] {
        let mut before = cpu(ENTRY);
        before.set(Register::Rbx, 0x1234_5678_0000_0020);
        if prefixes[0] == 0x64 {
            before.fs_base = segment;
            before.gs_base = other_segment;
        } else {
            before.fs_base = other_segment;
            before.gs_base = segment;
        }
        let mut after = before.clone();
        after.xmm[0] = LOW;
        after.ymm_high[0] = HIGH;
        // VMOVDQU ymm0, ymmword ptr fs/gs:[ebx]. Only the selected segment
        // with the truncated offset is mapped. Both legacy-prefix orders apply.
        let [a, b] = prefixes;
        check(
            &[a, b, 0xC5, 0xFE, 0x6F, 0x03],
            &before,
            &after,
            segment,
            &input,
            &input,
            false,
        );
    }
}

#[test]
fn register_only_and_no_modrm_overrides_remain_reserved() {
    let before = cpu(ENTRY);
    let input = image();
    // SDM Vol. 2A, 2.1.1 reserves 67H without a memory operand.
    // The decoder leaves this usage unsupported rather than choosing an
    // architectural result for VMOVDQU register and VZEROUPPER.
    check(
        &[0x67, 0xC5, 0xFA, 0x6F, 0xC1],
        &before,
        &before,
        DATA,
        &input,
        &input,
        true,
    );
    check(
        &[0x67, 0xC5, 0xF8, 0x77],
        &before,
        &before,
        DATA,
        &input,
        &input,
        true,
    );
}

#[test]
fn illegal_legacy_prefixes_remain_refused_with_address_size() {
    let mut before = cpu(ENTRY);
    before.set(Register::Rbx, DATA);
    let input = image();
    for illegal in [0x66, 0xF2, 0xF3, 0xF0, 0x48] {
        for (a, b) in [(0x67, illegal), (illegal, 0x67)] {
            check(
                &[a, b, 0xC5, 0xFA, 0x6F, 0x03],
                &before,
                &before,
                DATA,
                &input,
                &input,
                true,
            );
        }
    }
}

#[test]
fn deferred_address_forms_remain_refused_without_side_effects() {
    let mut before = cpu(ENTRY);
    before.set(Register::Rsi, DATA + 16);
    before.set(Register::Rdi, DATA);
    before.xmm[9] = u128::MAX;
    before.xmm[10] = u128::MAX;
    let input = image();
    // VPGATHERDD xmm3, [esi+xmm9*4], xmm10 uses VSIB vector addressing.
    // VMASKMOVDQU xmm3, xmm9 implicitly addresses EDI under 67H.
    // These valid encodings are deliberately outside the implemented subset.
    for code in [
        &[0x67, 0xC4, 0xA2, 0x29, 0x90, 0x1C, 0x8E][..],
        &[0x67, 0xC4, 0xC1, 0x79, 0xF7, 0xD9][..],
    ] {
        check(code, &before, &before, DATA, &input, &input, true);
    }
}
