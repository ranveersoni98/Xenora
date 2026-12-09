// SPDX-License-Identifier: GPL-3.0-or-later

// Per-flag liveness in the DBT (#1903). Included into `dbt::tests::flag_liveness`.
//
// The expected masks are derived by hand from the Intel SDM flag effects of
// each instruction (Vol. 2, instruction pages; Vol. 1, Appendix B for the
// condition codes), not from the liveness code. The agreement tests compare
// the translated engine with the interpreter, which always writes every flag
// an instruction defines, at every budget cut and at a fault.

const CF: u8 = CF_BIT;
const ZF: u8 = ZF_BIT;
const SF: u8 = SF_BIT;
const OF: u8 = OF_BIT;
const PF: u8 = PF_BIT;
const AF: u8 = AF_BIT;
const ALL: u8 = ALL_FLAGS;

const ADD_EAX_EBX: [u8; 2] = [0x01, 0xD8];
const SUB_EAX_EBX: [u8; 2] = [0x29, 0xD8];
const CMP_EAX_EBX: [u8; 2] = [0x39, 0xD8];
const CMP_ECX_EDX: [u8; 2] = [0x39, 0xD1];
const TEST_ECX_ECX: [u8; 2] = [0x85, 0xC9];
const XOR_EDI_EDI: [u8; 2] = [0x31, 0xFF];
const INC_ECX: [u8; 2] = [0xFF, 0xC1];
const ADC_ECX_EDX: [u8; 2] = [0x11, 0xD1];
const BT_ECX_EDX: [u8; 3] = [0x0F, 0xA3, 0xD1];
const BSF_ECX_EDX: [u8; 3] = [0x0F, 0xBC, 0xCA];
const MOV_EDX_MEM_RCX: [u8; 2] = [0x8B, 0x11];
/// andn eax, ebx, ecx (VEX.LZ.0F38.W0 F2 /r).
const ANDN_EAX_EBX_ECX: [u8; 5] = [0xC4, 0xE2, 0x60, 0xF2, 0xC1];
const HLT: u8 = 0xF4;

fn program(parts: &[&[u8]]) -> Vec<u8> {
    let mut code: Vec<u8> = parts.concat();
    code.push(HLT);
    code
}

fn live_masks(code: &[u8]) -> Vec<u8> {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    let mut insns = Vec::new();
    decode_block(&memory, ENTRY, MAX_BLOCK_INSTRUCTIONS, &mut insns).unwrap();
    flags_live_after(&insns)[..insns.len()].to_vec()
}

#[test]
fn condition_codes_read_the_sdm_flags() {
    // Appendix B: O, B, E, BE, S, P, L, LE and their negations.
    let expected = [OF, CF, ZF, CF | ZF, SF, PF, SF | OF, ZF | SF | OF];
    for code in 0..16u8 {
        assert_eq!(
            condition_flags(code),
            expected[usize::from(code >> 1)],
            "cc {code:#x}"
        );
    }
}

#[test]
fn a_full_writer_still_makes_every_earlier_flag_dead() {
    let code = program(&[&ADD_EAX_EBX, &CMP_EAX_EBX]);
    assert_eq!(live_masks(&code), [0, ALL, ALL]);
}

#[test]
fn logical_operations_leave_only_af_live() {
    // TEST writes CF, OF, SF, ZF and PF and leaves AF undefined, which the
    // translator keeps unchanged.
    let code = program(&[&ADD_EAX_EBX, &TEST_ECX_ECX]);
    assert_eq!(live_masks(&code), [AF, ALL, ALL]);
}

#[test]
fn inc_leaves_only_cf_live() {
    let code = program(&[&SUB_EAX_EBX, &INC_ECX]);
    assert_eq!(live_masks(&code), [CF, ALL, ALL]);
}

#[test]
fn setcc_keeps_only_its_condition_flags() {
    // setl dl reads SF and OF; the second compare writes every flag.
    let setl_dl: &[u8] = &[0x0F, 0x9C, 0xC2];
    let code = program(&[&CMP_EAX_EBX, setl_dl, &CMP_ECX_EDX]);
    assert_eq!(live_masks(&code), [SF | OF, 0, ALL, ALL]);
}

#[test]
fn cmov_reads_add_to_what_a_logical_operation_leaves() {
    // cmovb edx, esi reads CF; xor edi, edi leaves AF.
    let cmovb: &[u8] = &[0x0F, 0x42, 0xD6];
    let code = program(&[&CMP_EAX_EBX, cmovb, &XOR_EDI_EDI]);
    assert_eq!(live_masks(&code), [CF | AF, AF, ALL, ALL]);
}

#[test]
fn adc_keeps_the_carry_live() {
    let code = program(&[&CMP_EAX_EBX, &ADC_ECX_EDX, &CMP_EAX_EBX]);
    assert_eq!(live_masks(&code), [CF, 0, ALL, ALL]);
}

#[test]
fn bit_test_and_scan_write_only_their_flag() {
    // BT writes CF and BSF writes ZF; the SDM leaves the others undefined and
    // the translator keeps them.
    let code = program(&[&SUB_EAX_EBX, &BT_ECX_EDX, &BSF_ECX_EDX]);
    assert_eq!(live_masks(&code), [ALL & !CF & !ZF, ALL & !ZF, ALL, ALL]);
}

#[test]
fn memory_access_and_vex_forms_keep_every_flag_live() {
    let memory = program(&[&ADD_EAX_EBX, &MOV_EDX_MEM_RCX, &CMP_EAX_EBX]);
    assert_eq!(live_masks(&memory)[0], ALL);
    let vex = program(&[&ADD_EAX_EBX, &ANDN_EAX_EBX_ECX, &CMP_EAX_EBX]);
    assert_eq!(live_masks(&vex)[0], ALL);
}

/// `mov r32, imm32` for EAX, EBX, ECX, EDX or ESI.
fn mov(register: u8, value: u32) -> Vec<u8> {
    let mut bytes = vec![0xB8 + register];
    bytes.extend_from_slice(&value.to_le_bytes());
    bytes
}

const EAX: u8 = 0;
const ECX: u8 = 1;
const EDX: u8 = 2;
const EBX: u8 = 3;
const ESI: u8 = 6;

/// Pairs whose comparison sets each flag both ways: signed overflow, borrow,
/// equality with even parity, a negative result and an auxiliary borrow.
const PAIRS: [(u32, u32); 6] = [
    (0x7FFF_FFFF, 0xFFFF_FFFF),
    (0, 1),
    (5, 5),
    (0x8000_0000, 1),
    (0x10, 0x01),
    (0x0F, 0x01),
];

/// Run `code` on the interpreter and on both translated engines at every
/// budget up to one past its instruction count.
fn agree_at_every_budget(code: &[u8], instructions: usize) {
    for budget in 1..=instructions + 1 {
        agree_three_ways(code, MemoryPermissions::READ_EXECUTE, budget);
    }
}

#[test]
fn dead_flags_allow_64_bit_add_sub_immediates() {
    let code = program(&[
        // mov rax, i64::MAX
        &[0x48, 0xB8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
        &[0x48, 0x83, 0xC0, 1],            // add rax, 1 (sign-extended imm8)
        &[0x48, 0x2D, 0xFF, 0x0F, 0, 0],   // sub rax, 4095 (accumulator form)
        &[0x49, 0x83, 0xC0, 0xFF],         // add r8, -1
        &[0x83, 0xE8, 1],                  // sub eax, 1 (zero-extends the result)
        &[0x48, 0x81, 0xC1, 0, 0x10, 0, 0], // add rcx, 4096 (outside imm12)
        &[0x48, 0x83, 0xC0, 1],            // add rax, 1 (live flags at HLT)
    ]);
    let masks = live_masks(&code);
    assert_eq!(&masks[1..6], &[0; 5]);
    assert_eq!(masks[6], ALL);

    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut insns = Vec::new();
    let block = decode_block(&memory, ENTRY, MAX_BLOCK_INSTRUCTIONS, &mut insns).unwrap();
    let mut asm = Arm64Assembler::new();
    emit_translation_words(
        &mut asm,
        &mut Vec::new(),
        &insns,
        block.next_rip,
        MAX_BLOCK_INSTRUCTIONS,
        None,
    );
    // ARM64 ADD/SUB (immediate), without S, for X11, X9 and the two imm12s.
    let immediates: Vec<_> = asm
        .instructions()
        .iter()
        .copied()
        .filter(|word| matches!(word & 0xFFC0_0000, 0x9100_0000 | 0xD100_0000))
        .collect();
    assert_eq!(immediates, [0x9100_052B, 0xD13F_FD2B]);

    agree_at_every_budget(&code, 8);
}

#[test]
fn every_setcc_condition_agrees_with_the_interpreter() {
    for cc in 0..16u8 {
        for (left, right) in PAIRS {
            let setcc: &[u8] = &[0x0F, 0x90 + cc, 0xC2];
            let code = program(&[
                &mov(EAX, left),
                &mov(EBX, right),
                &CMP_EAX_EBX,
                setcc,
                &CMP_ECX_EDX,
            ]);
            agree_at_every_budget(&code, 6);
        }
    }
}

#[test]
fn every_cmov_condition_agrees_with_the_interpreter() {
    for cc in 0..16u8 {
        for (left, right) in PAIRS {
            let cmov: &[u8] = &[0x0F, 0x40 + cc, 0xD6];
            let code = program(&[
                &mov(EAX, left),
                &mov(EBX, right),
                &mov(ESI, 0x1234),
                &CMP_EAX_EBX,
                cmov,
                &XOR_EDI_EDI,
            ]);
            agree_at_every_budget(&code, 7);
        }
    }
}

#[test]
fn partial_writers_keep_the_earlier_flags_they_leave() {
    for (left, right) in PAIRS {
        let operands = [
            mov(EAX, left),
            mov(EBX, right),
            mov(ECX, right),
            mov(EDX, 3),
        ];
        let sequences: [&[&[u8]]; 6] = [
            &[&ADD_EAX_EBX, &TEST_ECX_ECX],
            &[&SUB_EAX_EBX, &INC_ECX],
            &[&ADD_EAX_EBX, &XOR_EDI_EDI],
            &[&CMP_EAX_EBX, &ADC_ECX_EDX, &CMP_EAX_EBX],
            &[&SUB_EAX_EBX, &BT_ECX_EDX, &BSF_ECX_EDX],
            &[&ADD_EAX_EBX, &ANDN_EAX_EBX_ECX, &CMP_EAX_EBX],
        ];
        for sequence in sequences {
            let mut parts: Vec<&[u8]> = operands.iter().map(Vec::as_slice).collect();
            parts.extend_from_slice(sequence);
            let code = program(&parts);
            agree_at_every_budget(&code, parts.len() + 1);
        }
    }
}

#[test]
fn a_fault_after_a_partial_writer_reports_exact_flags() {
    // RCX = 0 is unmapped, so the load faults after the ADD. The ADD flags
    // must all be stored even though TEST would overwrite most of them.
    for (left, right) in PAIRS {
        let code = program(&[
            &mov(EAX, left),
            &mov(EBX, right),
            &ADD_EAX_EBX,
            &MOV_EDX_MEM_RCX,
            &TEST_ECX_ECX,
        ]);
        let expected = interpreted(&code, MemoryPermissions::READ_EXECUTE, 16);
        assert!(matches!(expected.exit_reason, ExitReason::MemoryFault(_)));
        agree_at_every_budget(&code, 6);
    }
}
