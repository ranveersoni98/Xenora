// SPDX-License-Identifier: GPL-3.0-or-later

//! Legacy MASKMOVDQU address-size tests against Intel SDM Vol. 2B,
//! "MASKMOVDQU", and Vol. 1, section 3.3.7.1 (effective addresses).
//! The mandatory 66H opcode prefix selects XMM operands. In 64-bit mode
//! the implicit address comes from RDI, or zero-extended EDI with 67H.
//! The source and mask are read-only, and mask byte bit 7 selects each write.
//! All destinations stay within their respective 4 GiB address window.
//!
//! The fault tests additionally pin Xenora's byte-access policy. Intel
//! expressly allows implementation-dependent faults even for an all-zero
//! mask. Suppression of masked-off accesses and precise byte-level fault
//! addresses are assertions about the guest memory model.

use xenora_loader::cpu::{
    CpuState, ExecutionResult, ExitReason, Interpreter, Mxcsr, RFlags, Register, X87State,
};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryError, MemoryPermissions};

const ENTRY: u64 = 0x1000;
const LOW: u64 = 0x8000_4000;
const HIGH: u64 = 0x12_8000_4000;
const PAGE: usize = 0x1000;
const SENTINEL_LOW: u8 = 0xA5;
const SENTINEL_HIGH: u8 = 0x5A;

// ModRM CA: mod=11, reg=001 (data in XMM1), r/m=010 (mask in XMM2).
const ADDRESS32: &[u8] = &[0x67, 0x66, 0x0F, 0xF7, 0xCA];
const ADDRESS64: &[u8] = &[0x66, 0x0F, 0xF7, 0xCA];
const DATA: [u8; 16] = [
    0x11, 0xC2, 0x33, 0x74, 0x55, 0x96, 0x77, 0x08, 0x89, 0x1A, 0x2B, 0x3C, 0x4D, 0x6E, 0x7F, 0xF0,
];
const MIXED_MASK: [u8; 16] = [
    0x80, 0x7F, 0x00, 0xC3, 0x01, 0xFF, 0x40, 0x81, 0x7E, 0x80, 0x00, 0x11, 0xFE, 0x01, 0x42, 0x9A,
];

fn seed_state(target: u64, mask: [u8; 16]) -> CpuState {
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.gpr = std::array::from_fn(|i| 0x1234_5678_9876_5400 + i as u64);
    cpu.set(Register::Rdi, target);
    cpu.flags = RFlags {
        cf: true,
        zf: false,
        sf: true,
        of: true,
        pf: false,
        af: true,
    };
    cpu.df = true;
    cpu.fs_base = 0x6000;
    cpu.gs_base = 0x9000;
    cpu.xmm = std::array::from_fn(|i| 0x9876_5432_1000_1188_AABB_CCDD_EEFF_0000 + i as u128);
    cpu.ymm_high = std::array::from_fn(|i| 0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00 + i as u128);
    cpu.xmm[1] = u128::from_le_bytes(DATA);
    cpu.xmm[2] = u128::from_le_bytes(mask);
    cpu.mxcsr = Mxcsr(0x5F81);
    cpu.x87 = X87State {
        control: 0x077F,
        status: 0x0100,
        tag: 0xFFFE,
    };
    cpu
}

fn machine(code: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
}

fn map_page(memory: &mut GuestMemory, base: u64, permissions: MemoryPermissions, sentinel: u8) {
    memory
        .map_region_with_data(base, PAGE, permissions, &[sentinel; PAGE])
        .unwrap();
}

fn page(memory: &GuestMemory, base: u64) -> [u8; PAGE] {
    let mut contents = [0; PAGE];
    memory.read_bytes(base, &mut contents).unwrap();
    contents
}

fn run_both(cpu: &CpuState, memory: &GuestMemory) -> [(ExecutionResult, GuestMemory); 2] {
    let mut interpreted_memory = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut interpreted_memory, 1).run();
    let mut translated_memory = memory.clone();
    let translated =
        DbtEngine::new(64 * 1024)
            .unwrap()
            .run(&mut cpu.clone(), &mut translated_memory, 1);
    [
        (interpreted, interpreted_memory),
        (translated, translated_memory),
    ]
}

fn assert_retired(result: &ExecutionResult, cpu: &CpuState, code: &[u8]) {
    assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
    assert_eq!(result.instructions_executed, 1);
    let mut expected = cpu.clone();
    expected.rip += code.len() as u64;
    assert_eq!(result.final_state, expected);
}

#[test]
fn address_size_selects_the_edi_or_rdi_page_and_only_selected_bytes() {
    // EDI has bit 31 set, distinguishing zero extension from sign extension.
    // The two mappings share the same low 32 bits. Their sentinels differ.
    let offset = 0x23;
    let cpu = seed_state(HIGH + offset as u64, MIXED_MASK);
    for (code, target_is_low) in [(ADDRESS32, true), (ADDRESS64, false)] {
        let mut memory = machine(code);
        map_page(
            &mut memory,
            LOW,
            MemoryPermissions::READ_WRITE,
            SENTINEL_LOW,
        );
        map_page(
            &mut memory,
            HIGH,
            MemoryPermissions::READ_WRITE,
            SENTINEL_HIGH,
        );

        let mut low_expected = [SENTINEL_LOW; PAGE];
        let mut high_expected = [SENTINEL_HIGH; PAGE];
        let destination = if target_is_low {
            &mut low_expected
        } else {
            &mut high_expected
        };
        // Independently enumerated from bit 7 of MIXED_MASK.
        for lane in [0, 3, 5, 7, 9, 12, 15] {
            destination[offset + lane] = DATA[lane];
        }
        for (result, actual) in run_both(&cpu, &memory) {
            assert_retired(&result, &cpu, code);
            assert_eq!(page(&actual, LOW), low_expected);
            assert_eq!(page(&actual, HIGH), high_expected);
        }
    }
}

#[test]
fn model_ignores_nonselected_inaccessible_bytes() {
    let offset = PAGE - 5;
    let mut mask = [0x7F; 16];
    mask[0] = 0x81;
    mask[3] = 0xFF;
    let cpu = seed_state(HIGH + offset as u64, mask);
    let mut memory = machine(ADDRESS32);
    map_page(
        &mut memory,
        LOW,
        MemoryPermissions::READ_WRITE,
        SENTINEL_LOW,
    );
    map_page(
        &mut memory,
        HIGH,
        MemoryPermissions::READ_WRITE,
        SENTINEL_HIGH,
    );
    // Only the first five bytes of the destination are mapped. Xenora's
    // model ignores the inaccessible tail because its mask signs are clear.
    let mut expected = [SENTINEL_LOW; PAGE];
    expected[offset] = DATA[0];
    expected[offset + 3] = DATA[3];
    for (result, actual) in run_both(&cpu, &memory) {
        assert_retired(&result, &cpu, ADDRESS32);
        assert_eq!(page(&actual, LOW), expected);
        assert_eq!(page(&actual, HIGH), [SENTINEL_HIGH; PAGE]);
    }

    // A wholly unselected and inaccessible target also retires in Xenora.
    // Nonzero mask bytes with clear sign bits must not enable any writes.
    for mask in [[0; 16], [0x7F; 16]] {
        let cpu = seed_state(HIGH + PAGE as u64 + 3, mask);
        for (result, actual) in run_both(&cpu, &memory) {
            assert_retired(&result, &cpu, ADDRESS32);
            assert_eq!(page(&actual, LOW), [SENTINEL_LOW; PAGE]);
            assert_eq!(page(&actual, HIGH), [SENTINEL_HIGH; PAGE]);
        }
    }
}

#[test]
fn model_reports_the_first_selected_inaccessible_byte() {
    let offset = PAGE - 5;
    // Lanes 5 and 6 are inaccessible but masked off. The first selected
    // byte is lane 7, followed by lane 14. No selected byte precedes the
    // fault, so this does not assert ordering of partial writes on hardware.
    let mut mask = [0x7F; 16];
    mask[7] = 0x80;
    mask[14] = 0xFE;
    let cpu = seed_state(HIGH + offset as u64, mask);
    let first_selected = LOW + offset as u64 + 7;
    for protected in [false, true] {
        let mut memory = machine(ADDRESS32);
        map_page(
            &mut memory,
            LOW,
            MemoryPermissions::READ_WRITE,
            SENTINEL_LOW,
        );
        map_page(
            &mut memory,
            HIGH,
            MemoryPermissions::READ_WRITE,
            SENTINEL_HIGH,
        );
        // A wrong implementation using RDI instead of EDI can write the
        // high mapping, including the otherwise inaccessible selected bytes.
        map_page(
            &mut memory,
            HIGH + PAGE as u64,
            MemoryPermissions::READ_WRITE,
            SENTINEL_HIGH,
        );
        let error = if protected {
            map_page(
                &mut memory,
                LOW + PAGE as u64,
                MemoryPermissions::READ_ONLY,
                SENTINEL_LOW,
            );
            MemoryError::PermissionViolation {
                address: first_selected,
                required: "write",
            }
        } else {
            MemoryError::UnmappedAddress(first_selected)
        };
        for (result, actual) in run_both(&cpu, &memory) {
            assert_eq!(result.exit_reason, ExitReason::MemoryFault(error));
            assert_eq!(result.instructions_executed, 0);
            assert_eq!(result.final_state, cpu);
            assert_eq!(page(&actual, LOW), [SENTINEL_LOW; PAGE]);
            assert_eq!(page(&actual, HIGH), [SENTINEL_HIGH; PAGE]);
            assert_eq!(page(&actual, HIGH + PAGE as u64), [SENTINEL_HIGH; PAGE]);
            if protected {
                assert_eq!(page(&actual, LOW + PAGE as u64), [SENTINEL_LOW; PAGE]);
            }
        }
    }
}
