// SPDX-License-Identifier: GPL-3.0-or-later

//! Boundary-focused MUL/IMUL/DIV/IDIV memory-operand verification.

use xenora_loader::cpu::{CpuState, ExitReason, Interpreter, Register};
use xenora_loader::dbt::DbtEngine;
use xenora_loader::memory::{GuestMemory, MemoryPermissions};

const ENTRY: u64 = 0x1000;
const DATA: u64 = 0x4000;
const REGION_LEN: usize = 0x100;
const POISON: u64 = 0x5A5A_5A5A_5A5A_5A5A;

fn mask(bits: u32) -> u64 {
    if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

fn sign_extend(value: u64, bits: u32) -> i128 {
    let shift = 64 - bits;
    (((value & mask(bits)) << shift) as i64 >> shift) as i128
}

fn prefix(bits: u32) -> Vec<u8> {
    match bits {
        16 => vec![0x66],
        64 => vec![0x48],
        _ => Vec::new(),
    }
}

fn group_memory(bits: u32, digit: u8) -> Vec<u8> {
    let mut code = prefix(bits);
    code.push(if bits == 8 { 0xF6 } else { 0xF7 });
    code.push((digit << 3) | 3); // mod=00, rm=[rbx]
    code.push(0xF4);
    code
}

fn machine(code: &[u8], data: &[u8]) -> GuestMemory {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, code)
        .unwrap();
    memory
        .map_region_with_data(DATA, REGION_LEN, MemoryPermissions::READ_ONLY, data)
        .unwrap();
    memory
}

fn cpu() -> CpuState {
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.gpr = [POISON; 16];
    cpu.set(Register::Rbx, DATA);
    cpu
}

fn data_image(value: u64, bits: u32) -> Vec<u8> {
    let mut data = vec![0xC3; REGION_LEN];
    data[..(bits / 8) as usize].copy_from_slice(&value.to_le_bytes()[..(bits / 8) as usize]);
    data
}

fn run_both(cpu: &CpuState, memory: &GuestMemory) -> [xenora_loader::cpu::ExecutionResult; 2] {
    let mut im = memory.clone();
    let interpreted = Interpreter::new(cpu.clone(), &mut im, 4).run();
    let mut tm = memory.clone();
    let mut tc = cpu.clone();
    let translated = DbtEngine::new(1024 * 1024)
        .unwrap()
        .run(&mut tc, &mut tm, 4);
    [interpreted, translated]
}

fn write_partial(cpu: &mut CpuState, register: Register, bits: u32, value: u64) {
    let width_mask = mask(bits);
    let old = cpu.get(register);
    cpu.set(
        register,
        if bits >= 32 {
            value & width_mask
        } else {
            (old & !width_mask) | (value & width_mask)
        },
    );
}

fn set_ax_dx(cpu: &mut CpuState, bits: u32, low: u64, high: u64) {
    if bits == 8 {
        // Byte forms use AX: the low byte is AL and the high byte is AH.
        write_partial(cpu, Register::Rax, 16, ((high & 0xff) << 8) | (low & 0xff));
    } else {
        write_partial(cpu, Register::Rax, bits, low);
        write_partial(cpu, Register::Rdx, bits, high);
    }
}

fn expect_ax_dx(cpu: &CpuState, bits: u32, low: u64, high: u64) -> CpuState {
    let mut expected = cpu.clone();
    set_ax_dx(&mut expected, bits, low, high);
    expected.rip = ENTRY + 3 + u64::from(bits == 16 || bits == 64);
    expected
}

#[test]
fn memory_multiplication_writes_the_independently_derived_wide_product() {
    for bits in [8u32, 16, 32, 64] {
        for signed in [false, true] {
            let left = match bits {
                8 => 0xfd,
                16 => 0xfffd,
                32 => 0xffff_fffd,
                _ => 0xffff_ffff_ffff_fffd,
            };
            let right = match bits {
                8 => 0xfb,
                16 => 0xfffb,
                32 => 0xffff_fffb,
                _ => 0xffff_ffff_ffff_fffb,
            };
            let mut cpu = cpu();
            write_partial(&mut cpu, Register::Rax, bits, left);
            let product = if signed {
                let value = sign_extend(left, bits) * sign_extend(right, bits);
                value as u128
            } else {
                u128::from(left & mask(bits)) * u128::from(right & mask(bits))
            };
            let low = (product & u128::from(mask(bits))) as u64;
            let high = ((product >> bits) & u128::from(mask(bits))) as u64;
            let code = group_memory(bits, if signed { 5 } else { 4 });
            let memory = machine(&code, &data_image(right, bits));
            let mut expected = expect_ax_dx(&cpu, bits, low, high);
            for mut result in run_both(&cpu, &memory) {
                assert_eq!(
                    result.exit_reason,
                    ExitReason::Halt,
                    "{bits} signed={signed}"
                );
                // Multiplication leaves most flags undefined; only CF/OF are architectural.
                let sign_extension = if signed && (low & (1u64 << (bits - 1))) != 0 {
                    mask(bits)
                } else {
                    0
                };
                let overflow = high != sign_extension;
                assert_eq!(result.final_state.flags.cf, overflow);
                assert_eq!(result.final_state.flags.of, overflow);
                expected.flags.cf = overflow;
                expected.flags.of = overflow;
                result.final_state.flags.zf = false;
                result.final_state.flags.sf = false;
                result.final_state.flags.pf = false;
                result.final_state.flags.af = false;
                expected.flags.zf = false;
                expected.flags.sf = false;
                expected.flags.pf = false;
                expected.flags.af = false;
                assert_eq!(result.final_state, expected, "{bits} signed={signed}");
            }
        }
    }
}

/// Run one case through the DBT engine only and report its fallback count.
fn run_dbt_native(
    cpu: &CpuState,
    memory: &GuestMemory,
    budget: usize,
) -> (xenora_loader::cpu::ExecutionResult, usize) {
    let mut mem = memory.clone();
    let mut tc = cpu.clone();
    let mut engine = DbtEngine::new(1024 * 1024).unwrap();
    let result = engine.run(&mut tc, &mut mem, budget);
    let fallbacks = engine.metrics.interpreter_fallbacks;
    (result, fallbacks)
}

#[test]
fn native_mul_imul_match_hand_derived_products_flags_and_never_fall_back() {
    for bits in [8u32, 16, 32, 64] {
        for signed in [false, true] {
            for source_is_memory in [true, false] {
                let left = match bits {
                    8 => 0xfd,
                    16 => 0xfffd,
                    32 => 0xffff_fffd,
                    _ => 0xffff_ffff_ffff_fffd,
                };
                let right = match bits {
                    8 => 0xfb,
                    16 => 0xfffb,
                    32 => 0xffff_fffb,
                    _ => 0xffff_ffff_ffff_fffb,
                };
                let mut cpu = cpu();
                write_partial(&mut cpu, Register::Rax, bits, left);
                cpu.set(Register::Rcx, right);
                let product = if signed {
                    (sign_extend(left, bits) * sign_extend(right, bits)) as u128
                } else {
                    u128::from(left & mask(bits)) * u128::from(right & mask(bits))
                };
                let low = (product & u128::from(mask(bits))) as u64;
                let high = ((product >> bits) & u128::from(mask(bits))) as u64;
                let digit = if signed { 5 } else { 4 };
                let mut code = prefix(bits);
                code.push(if bits == 8 { 0xF6 } else { 0xF7 });
                // Memory form reads [rbx]; register form reads RCX.
                code.push((digit << 3) | if source_is_memory { 3 } else { 0xC1 });
                code.push(0xF4);
                let memory = machine(&code, &data_image(right, bits));
                let (result, fallbacks) = run_dbt_native(&cpu, &memory, 4);
                assert_eq!(
                    result.exit_reason,
                    ExitReason::Halt,
                    "{bits} signed={signed}"
                );
                assert_eq!(
                    fallbacks, 0,
                    "{bits} signed={signed} mem={source_is_memory}"
                );
                let got_ax = if bits == 8 {
                    result.final_state.get(Register::Rax) & 0xFF
                } else {
                    result.final_state.get(Register::Rax) & mask(bits)
                };
                let got_dx = if bits == 8 {
                    (result.final_state.get(Register::Rax) >> 8) & 0xFF
                } else {
                    result.final_state.get(Register::Rdx) & mask(bits)
                };
                assert_eq!(got_ax, low, "{bits} signed={signed} mem={source_is_memory}");
                assert_eq!(
                    got_dx, high,
                    "{bits} signed={signed} mem={source_is_memory}"
                );
                // Hand-derived overflow: unsigned needs a nonzero high half;
                // signed needs the high half to be the sign extension of the low.
                let overflow = if signed {
                    let sign_extension = if low & (1u64 << (bits - 1)) != 0 {
                        mask(bits)
                    } else {
                        0
                    };
                    high != sign_extension
                } else {
                    high != 0
                };
                assert_eq!(
                    result.final_state.flags.cf, overflow,
                    "{bits} signed={signed}"
                );
                assert_eq!(
                    result.final_state.flags.of, overflow,
                    "{bits} signed={signed}"
                );
            }
        }
    }
}

#[test]
fn native_imul2_forms_match_hand_derived_products_and_flags() {
    // (code, setup, expected low64, expected overflow) — all hand-derived.
    // imul eax, ecx: 0x10000 * 0x10000 = 0x1_0000_0000, low32=0, overflows.
    // imul eax, ecx, -5: 3 * -5 = -15, fits in 32 bits, no overflow.
    // imul rax, [rbx]: -1 * 16 = -16, no overflow.
    // imul rdx, rdx, imm32: -65536 * 65536 overflows i64... product is
    // -2^32, fits in i64, so no overflow; result low64 = 0xFFFF_FFFF_0000_0000.
    let cases: [(&[u8], u64, u64, u64, u64, bool); 4] = [
        (
            &[0x0F, 0xAF, 0xC1, 0xF4],
            0x0001_0000,
            0x0001_0000,
            0,
            0,
            true,
        ),
        (&[0x6B, 0xC1, 0xFB, 0xF4], 0, 3, 0, 0xFFFF_FFF1, false),
        (&[0x48, 0x0F, 0xAF, 0x03, 0xF4], u64::MAX, 0, 16, 0, false),
        (
            &[0x48, 0x69, 0xD2, 0x00, 0x00, 0x01, 0x00, 0xF4],
            0,
            0,
            0,
            0xFFFF_FFFF_0000_0000,
            false,
        ),
    ];
    for (index, (code, rax, rcx, rbx_value, expected, overflow)) in cases.iter().enumerate() {
        let mut cpu = cpu();
        cpu.set(Register::Rax, *rax);
        cpu.set(Register::Rcx, *rcx);
        cpu.set(Register::Rbx, DATA);
        if index == 2 {
            cpu.set(Register::Rax, u64::MAX); // -1 in RAX, source is memory
            cpu.set(Register::Rbx, DATA);
        }
        if index == 3 {
            cpu.set(Register::Rdx, (-65536i64) as u64);
        }
        let mut data = vec![0xC3; REGION_LEN];
        data[..8].copy_from_slice(&rbx_value.to_le_bytes());
        let memory = machine(code, &data);
        let (result, fallbacks) = run_dbt_native(&cpu, &memory, 4);
        assert_eq!(result.exit_reason, ExitReason::Halt, "case {index}");
        assert_eq!(fallbacks, 0, "case {index}");
        let dest = match index {
            0 | 1 => result.final_state.get(Register::Rax) & 0xFFFF_FFFF,
            2 => result.final_state.get(Register::Rax),
            _ => result.final_state.get(Register::Rdx),
        };
        let want = if index == 2 { u64::MAX - 15 } else { *expected };
        assert_eq!(dest, want, "case {index}");
        assert_eq!(result.final_state.flags.cf, *overflow, "case {index}");
        assert_eq!(result.final_state.flags.of, *overflow, "case {index}");
    }
    // Case 1 detail: EAX must be zero-extended from the 32-bit product.
    let mut cpu = cpu();
    cpu.set(Register::Rax, 0x0001_0000);
    cpu.set(Register::Rcx, 0x0001_0000);
    let memory = machine(&[0x0F, 0xAF, 0xC1, 0xF4], &data_image(0, 32));
    let (result, _) = run_dbt_native(&cpu, &memory, 4);
    assert_eq!(result.final_state.get(Register::Rax), 0);
}

#[test]
fn bigint_mulq_limb_loop_matches_the_0x566c7d0_shape() {
    // Replicates the observed limb body (RVA 0x566c750-0x566c850): per limb,
    // RDX:RAX = R13 * [r9+disp]; R14 = [rcx+disp] + RAX + carry_in (via the
    // alternating r11/r12 accumulator); [rcx+disp] = R14; next carry is the
    // accumulator plus the add carry. Expected values are derived in plain
    // Rust below, mirroring that instruction-by-instruction chain.
    const ACC: u64 = 0x4000;
    const FACTORS: u64 = 0x6000;
    let b: u64 = 0xFFFF_FFFF_FFFF_FFFB;
    let factors: [u64; 4] = [
        0xFFFF_FFFF_FFFF_FFFB,
        0x1234_5678_9ABC_DEF0,
        0xFFFF_FFFF_0000_0001,
        0x0000_0000_DEAD_BEEF,
    ];
    let acc_in: [u64; 4] = [
        0xFFFF_FFFF_FFFF_FFF0,
        0xFFFF_FFFF_FFFF_FFFF,
        0x0000_0000_0000_0001,
        0x8000_0000_0000_0000,
    ];
    let mut code: Vec<u8> = Vec::new();
    for i in 0..4 {
        let disp = (8 * i) as u8;
        // even limbs accumulate in R12 (carry-in in R11), odd in R11 (from R12)
        let (acc_reg_modrm_adc, acc_reg_modrm_add, xor_bytes, adc_zero_low) = if i % 2 == 0 {
            (0xE2u8, 0xF3u8, [0x4D, 0x33, 0xE4], 0xD4u8)
        } else {
            (0xDAu8, 0xF4u8, [0x4D, 0x33, 0xDB], 0xD3u8)
        };
        code.extend_from_slice(&[0x49, 0x8B, 0xC5]); // mov rax, r13
        code.extend_from_slice(&xor_bytes); // xor carry, carry
        code.extend_from_slice(&[0x49, 0xF7, 0x61, disp]); // mulq [r9+disp]
        code.extend_from_slice(&[0x4C, 0x8B, 0x71, disp]); // mov r14, [rcx+disp]
        code.extend_from_slice(&[0x4C, 0x03, 0xF0]); // add r14, rax
        code.extend_from_slice(&[0x4C, 0x13, acc_reg_modrm_adc]); // adc carry, rdx
        code.extend_from_slice(&[0x4D, 0x03, acc_reg_modrm_add]); // add r14, prev
        code.extend_from_slice(&[0x4C, 0x89, 0x71, disp]); // mov [rcx+disp], r14
        code.extend_from_slice(&[0x49, 0x83, adc_zero_low, 0x00]); // adc carry, 0
    }
    code.push(0xF4);
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    let mut acc_data = vec![0xC3; 32];
    for (i, v) in acc_in.iter().enumerate() {
        acc_data[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    memory
        .map_region_with_data(ACC, 32, MemoryPermissions::READ_WRITE, &acc_data)
        .unwrap();
    let mut factor_data = vec![0xC3; 32];
    for (i, v) in factors.iter().enumerate() {
        factor_data[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    memory
        .map_region_with_data(FACTORS, 32, MemoryPermissions::READ_ONLY, &factor_data)
        .unwrap();
    let mut cpu = CpuState::new(ENTRY, 0);
    cpu.set(Register::Rcx, ACC);
    cpu.set(Register::R9, FACTORS);
    cpu.set(Register::R13, b);
    cpu.set(Register::R11, 1); // initial carry into limb 0
    // Independent expectation, mirroring the guest chain limb by limb.
    let mut expected = acc_in;
    let mut carry_prev: u64 = 1;
    for i in 0..4 {
        let product = u128::from(b) * u128::from(factors[i]);
        let lo = product as u64;
        let hi = (product >> 64) as u64;
        let (s1, cf1) = expected[i].overflowing_add(lo);
        let accu = hi.wrapping_add(u64::from(cf1));
        let (s2, cf2) = s1.overflowing_add(carry_prev);
        expected[i] = s2;
        carry_prev = accu.wrapping_add(u64::from(cf2));
    }
    let (result, fallbacks) = run_dbt_native(&cpu, &memory, 64);
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(fallbacks, 0);
    let (_, mem_after) = {
        // Re-run capturing memory: run_dbt_native clones internally, so read
        // the accumulator back through a fresh DBT run on the same bytes.
        let mut mem = memory.clone();
        let mut tc = cpu.clone();
        let mut engine = DbtEngine::new(1024 * 1024).unwrap();
        let r = engine.run(&mut tc, &mut mem, 64);
        assert_eq!(engine.metrics.interpreter_fallbacks, 0);
        (r, mem)
    };
    for i in 0..4 {
        let got = mem_after.read_u64(ACC + 8 * i as u64).unwrap();
        assert_eq!(got, expected[i], "limb {i}");
    }
}

#[test]
fn memory_division_writes_quotient_and_remainder_or_faults_before_mutation() {
    for bits in [8u32, 16, 32, 64] {
        for signed in [false, true] {
            let divisor = 3u64;
            let low_dividend = 0x10u64;
            let mut cpu = cpu();
            set_ax_dx(&mut cpu, bits, low_dividend, 0);
            let width_mask = mask(bits);
            let dividend = if bits == 8 {
                u128::from(cpu.get(Register::Rax) & 0xffff)
            } else {
                (u128::from(cpu.get(Register::Rdx) & width_mask) << bits)
                    + u128::from(low_dividend & width_mask)
            };
            let quotient = if signed {
                sign_extend(low_dividend, bits) / sign_extend(divisor, bits)
            } else {
                (dividend / u128::from(divisor)) as i128
            };
            let remainder = if signed {
                sign_extend(low_dividend, bits) % sign_extend(divisor, bits)
            } else {
                (dividend % u128::from(divisor)) as i128
            };
            let (q, r) = (quotient as u64 & width_mask, remainder as u64 & width_mask);
            let code = group_memory(bits, if signed { 7 } else { 6 });
            let memory = machine(&code, &data_image(divisor, bits));
            let mut expected = expect_ax_dx(&cpu, bits, q, r);
            for mut result in run_both(&cpu, &memory) {
                assert_eq!(
                    result.exit_reason,
                    ExitReason::Halt,
                    "{bits} signed={signed}"
                );
                result.final_state.flags = Default::default();
                expected.flags = Default::default();
                assert_eq!(result.final_state, expected, "{bits} signed={signed}");
            }
        }
    }
}

#[test]
fn a_zero_memory_divisor_faults_without_mutating_any_state() {
    for bits in [8u32, 16, 32, 64] {
        for digit in [6u8, 7] {
            let cpu = cpu();
            let code = group_memory(bits, digit);
            let memory = machine(&code, &data_image(0, bits));
            for result in run_both(&cpu, &memory) {
                assert_eq!(
                    result.exit_reason,
                    ExitReason::DivideError,
                    "{bits} digit={digit}"
                );
                assert_eq!(result.final_state, cpu, "{bits} digit={digit}");
            }
        }
    }
}

#[test]
fn quotient_overflow_faults_without_mutating_any_state() {
    for bits in [8u32, 16, 32, 64] {
        for digit in [6u8, 7] {
            let mut cpu = cpu();
            set_ax_dx(&mut cpu, bits, 0, 1);
            let code = group_memory(bits, digit);
            let memory = machine(&code, &data_image(1, bits));
            for result in run_both(&cpu, &memory) {
                assert_eq!(
                    result.exit_reason,
                    ExitReason::DivideError,
                    "{bits} digit={digit}"
                );
                assert_eq!(result.final_state, cpu, "{bits} digit={digit}");
            }
        }
    }
}
