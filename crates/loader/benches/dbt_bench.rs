// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic interpreter and DBT timings.
//!
//! Set `XENORA_DBT_BENCH_JSON=<path>` to also write the results as one JSON
//! document (format version 1). Values the
//! benchmark cannot determine, such as the git revision outside a checkout,
//! are written as `null`. The benchmark cannot see build settings such as LTO,
//! so `XENORA_DBT_BENCH_BUILD_LABEL=<text>` records a label of your choosing
//! for them.
//!
//! Set `XENORA_DBT_BENCH_WORKLOAD` to `add-chain` (the default),
//! `branch-loop`, `call-return-loop`, `checked-memory`, `fp-loop`,
//! `crypto-loop`, `indirect-call-loop`, `polymorphic-loop`, `frame-loop`, `compare-loop`,
//! `gpr-cache-loop` or `xmm-cache-loop` to select an original
//! synthetic guest workload. Set `XENORA_DBT_BENCH_LINKING=off` to disable block
//! links (the default is `on`). Use `paired` to run both link modes each round,
//! alternating their order. Paired JSON exports append `.off.json` and
//! `.on.json` to the supplied path. Use `native` for experimental native branch
//! publication or `native-paired` to alternate indirect (`on`) and native modes.
//! The latter exports `.on.json` and `.native.json`. Use `predicted` for the
//! experimental dynamic branch and return prediction, or `predicted-paired` to
//! alternate ordinary and predicted linking. `hash` also enables the RIP hash
//! lookup and `hash-paired` alternates the predicted and hash modes. The JSON
//! comparison reports all modes.
//! Set `XENORA_DBT_BENCH_PROFILE=1` to collect separate, checked cold and warm
//! timing snapshots with runtime instrumentation outside the measured samples.
//! Set `XENORA_DBT_BENCH_COMPARE=<baseline.json>,<candidate.json>` to compare
//! two such documents instead of running the benchmark. The comparison is
//! refused, with exit status 1, unless both runs used the same host, workload,
//! build settings and sample counts.
//!
//! The benchmark target disables Cargo's test harness. To run the percentile
//! unit tests, build with
//! `cargo rustc --locked -p xenora-loader --bench dbt_bench --message-format=json -- --test`
//! and run the executable named by the benchmark's compiler-artifact message.

use std::hint::black_box;
use std::time::{Duration, Instant};
use xenora_loader::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, RFlags, Register};
use xenora_loader::dbt::{DbtEngine, DbtMetrics, DbtProfileSnapshot, LinkMetrics, RipHashMetrics};
use xenora_loader::memory::{GuestMemory, MemoryPermissions};
use xenora_loader::pe::{
    IMAGE_FILE_MACHINE_AMD64, IMAGE_SCN_MEM_EXECUTE, IMAGE_SCN_MEM_READ, PE32_PLUS_MAGIC, ParsedPe,
};

fn build_pe(code: &[u8]) -> Vec<u8> {
    let mut pe = Vec::new();
    pe.extend_from_slice(b"MZ");
    pe.resize(0x3C, 0);
    let e_lfanew: u32 = 0x80;
    pe.extend_from_slice(&e_lfanew.to_le_bytes());
    pe.resize(0x80, 0);
    pe.extend_from_slice(b"PE\0\0");
    pe.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    let num_sections: u16 = 1;
    pe.extend_from_slice(&num_sections.to_le_bytes());
    pe.extend_from_slice(&0x67300000u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    let opt_hdr_size: u16 = 112;
    pe.extend_from_slice(&opt_hdr_size.to_le_bytes());
    pe.extend_from_slice(&0x0022u16.to_le_bytes());
    pe.extend_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
    pe.push(14);
    pe.push(0);
    pe.extend_from_slice(&(code.len() as u32).to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    let entry_point_rva: u32 = 0x1000;
    pe.extend_from_slice(&entry_point_rva.to_le_bytes());
    pe.extend_from_slice(&0x1000u32.to_le_bytes());
    let image_base: u64 = 0x0000000140000000;
    pe.extend_from_slice(&image_base.to_le_bytes());
    pe.extend_from_slice(&0x1000u32.to_le_bytes());
    pe.extend_from_slice(&0x200u32.to_le_bytes());
    pe.extend_from_slice(&6u16.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&6u16.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    let size_of_image = 0x1000 + ((code.len() as u32 + 0xfff) & !0xfff);
    pe.extend_from_slice(&size_of_image.to_le_bytes());
    pe.extend_from_slice(&0x200u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&3u16.to_le_bytes());
    pe.extend_from_slice(&0x8160u16.to_le_bytes());
    pe.extend_from_slice(&0x100000u64.to_le_bytes());
    pe.extend_from_slice(&0x1000u64.to_le_bytes());
    pe.extend_from_slice(&0x100000u64.to_le_bytes());
    pe.extend_from_slice(&0x1000u64.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    let mut sec_name = [0u8; 8];
    sec_name[..5].copy_from_slice(b".text");
    pe.extend_from_slice(&sec_name);
    pe.extend_from_slice(&(code.len() as u32).to_le_bytes());
    pe.extend_from_slice(&0x1000u32.to_le_bytes());
    let raw_size = (code.len() as u32 + 0x1ff) & !0x1ff;
    pe.extend_from_slice(&raw_size.to_le_bytes());
    pe.extend_from_slice(&0x200u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&0u32.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&0u16.to_le_bytes());
    pe.extend_from_slice(&(IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_EXECUTE).to_le_bytes());
    pe.resize(0x200, 0);
    pe.extend_from_slice(code);
    pe.resize(0x200 + raw_size as usize, 0);
    pe
}

const ADDS: usize = 10_000;
const BRANCH_ITERATIONS: usize = 5_000;
const MEMORY_ITERATIONS: usize = 2_000;
const CALL_ITERATIONS: usize = 3_000;
const COMPUTE_ITERATIONS: usize = 1_000;
const FRAME_ITERATIONS: usize = 60;
const UPDATES_PER_FRAME: usize = 32;
const COMPARE_ITERATIONS: usize = 3_000;
const REGISTER_CACHE_ITERATIONS: usize = 1_000;
const BUDGET: usize = 20_000;
const STACK_TOP: u64 = 0x2000_8000;
const DATA_BASE: u64 = 0x2000_4000;

/// One original synthetic guest workload. The instruction count includes HLT.
#[derive(Debug)]
struct Workload {
    name: &'static str,
    code: Vec<u8>,
    instructions: usize,
    final_rax: u64,
    final_xmm: Vec<(usize, u128)>,
}

fn add_chain() -> Workload {
    let mut code = vec![0x48, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0]; // mov rax, 0
    for _ in 0..ADDS {
        code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x01]); // add rax, 1
    }
    code.push(0xF4); // hlt
    Workload {
        name: "add-chain",
        code,
        instructions: ADDS + 2,
        final_rax: ADDS as u64,
        final_xmm: Vec::new(),
    }
}

fn branch_loop() -> Workload {
    let mut code = vec![0x48, 0xB8];
    code.extend_from_slice(&(BRANCH_ITERATIONS as u64).to_le_bytes()); // mov rax, iterations
    let sub_at = code.len();
    code.extend_from_slice(&[0x48, 0x83, 0xE8, 0x01]); // sub rax, 1
    let after_jump = code.len() + 2;
    let displacement = (sub_at as isize - after_jump as isize) as i8;
    code.extend_from_slice(&[0x75, displacement as u8]); // jne the subtraction
    code.push(0xF4); // hlt
    Workload {
        name: "branch-loop",
        code,
        instructions: 1 + BRANCH_ITERATIONS * 2 + 1,
        final_rax: 0,
        final_xmm: Vec::new(),
    }
}

fn call_return_loop() -> Workload {
    // mov ecx, N; xor eax, eax
    let mut code = vec![0xB9];
    code.extend_from_slice(&(CALL_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0]);
    // loop: call helper; sub ecx, 1; jnz loop; hlt
    code.extend_from_slice(&[0xE8, 6, 0, 0, 0, 0x83, 0xE9, 1, 0x75, 0xF6, 0xF4]);
    // helper: add rax, 1; ret
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 1, 0xC3]);
    Workload {
        name: "call-return-loop",
        code,
        instructions: 2 + CALL_ITERATIONS * 5 + 1,
        final_rax: CALL_ITERATIONS as u64,
        final_xmm: Vec::new(),
    }
}

fn checked_memory() -> Workload {
    let mut code = vec![0x48, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0]; // mov rax, 0
    code.extend_from_slice(&[0x48, 0xB9]); // mov rcx, DATA_BASE
    code.extend_from_slice(&DATA_BASE.to_le_bytes());
    for _ in 0..MEMORY_ITERATIONS {
        code.extend_from_slice(&[0x89, 0x01]); // mov [rcx], eax
        code.extend_from_slice(&[0x8B, 0x01]); // mov eax, [rcx]
        code.extend_from_slice(&[0x83, 0xC0, 0x01]); // add eax, 1
        code.extend_from_slice(&[0x48, 0x83, 0xC1, 0x04]); // add rcx, 4
    }
    code.push(0xF4); // hlt
    Workload {
        name: "checked-memory",
        code,
        instructions: 2 + MEMORY_ITERATIONS * 4 + 1,
        final_rax: MEMORY_ITERATIONS as u64,
        final_xmm: Vec::new(),
    }
}

/// A short conditional backedge to the known beginning of a synthetic loop.
fn loop_backedge(code: &mut Vec<u8>, loop_at: usize) {
    let displacement = i8::try_from(loop_at as isize - (code.len() + 2) as isize).unwrap();
    code.extend_from_slice(&[0x75, displacement as u8]); // jnz loop
}

fn fp_loop() -> Workload {
    // Broadcast +1.0 to four lanes, then accumulate exactly one per iteration.
    // The multiply by 1.0 keeps all four IEEE binary32 lanes exact.
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(COMPUTE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0xB8, 0, 0, 0x80, 0x3F]); // mov eax, 1.0 bits
    code.extend_from_slice(&[0x66, 0x0F, 0x6E, 0xC0]); // movd xmm0, eax
    code.extend_from_slice(&[0x0F, 0xC6, 0xC0, 0]); // shufps xmm0, xmm0, 0
    code.extend_from_slice(&[0x0F, 0x28, 0xC8]); // movaps xmm1, xmm0
    let loop_at = code.len();
    code.extend_from_slice(&[0x0F, 0x58, 0xC1]); // addps xmm0, xmm1
    code.extend_from_slice(&[0x0F, 0x59, 0xC1]); // mulps xmm0, xmm1
    code.extend_from_slice(&[0x83, 0xE9, 1]); // sub ecx, 1
    loop_backedge(&mut code, loop_at);
    code.extend_from_slice(&[0x66, 0x0F, 0x7E, 0xC0, 0xF4]); // movd eax, xmm0; hlt
    let answer = (COMPUTE_ITERATIONS as f32 + 1.0).to_bits();
    let lanes = u128::from(answer) * 0x0000_0001_0000_0001_0000_0001_0000_0001;
    Workload {
        name: "fp-loop",
        code,
        instructions: 5 + COMPUTE_ITERATIONS * 4 + 2,
        final_rax: u64::from(answer),
        final_xmm: vec![(0, lanes)],
    }
}

fn crypto_loop() -> Workload {
    // AES S-box[0] = 0x63. Uniform columns are invariant under MixColumns;
    // inverse substitution with zero round key returns zero. Retain the
    // intermediate round so a pair of erroneous no-ops cannot pass the gate.
    let mut code = vec![0xB9];
    code.extend_from_slice(&(COMPUTE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0x66, 0x0F, 0xEF, 0xC0]); // pxor xmm0, xmm0
    code.extend_from_slice(&[0x66, 0x0F, 0xEF, 0xC9]); // pxor xmm1, xmm1
    code.extend_from_slice(&[0xB8, 3, 0, 0, 0]); // mov eax, 3
    code.extend_from_slice(&[0x66, 0x0F, 0x6E, 0xD8]); // movd xmm3, eax
    code.extend_from_slice(&[0xB8, 5, 0, 0, 0]); // mov eax, 5
    code.extend_from_slice(&[0x66, 0x0F, 0x6E, 0xE0]); // movd xmm4, eax
    let loop_at = code.len();
    code.extend_from_slice(&[0x66, 0x0F, 0x38, 0xDC, 0xC1]); // aesenc xmm0, xmm1
    code.extend_from_slice(&[0x0F, 0x28, 0xD0]); // movaps xmm2, xmm0
    code.extend_from_slice(&[0x66, 0x0F, 0x38, 0xDE, 0xC1]); // aesdec xmm0, xmm1
    code.extend_from_slice(&[0x0F, 0x28, 0xEB]); // movaps xmm5, xmm3
    code.extend_from_slice(&[0x66, 0x0F, 0x3A, 0x44, 0xEC, 0]); // pclmulqdq xmm5, xmm4, 0
    code.extend_from_slice(&[0x83, 0xE9, 1]); // sub ecx, 1
    loop_backedge(&mut code, loop_at);
    code.extend_from_slice(&[0x66, 0x0F, 0x7E, 0xE8, 0xF4]); // movd eax, xmm5; hlt
    Workload {
        name: "crypto-loop",
        code,
        instructions: 7 + COMPUTE_ITERATIONS * 7 + 2,
        // Polynomial product (x+1)(x²+1) = x³+x²+x+1.
        final_rax: 15,
        final_xmm: vec![(0, 0), (2, u128::from_le_bytes([0x63; 16])), (5, 15)],
    }
}

fn indirect_call_loop() -> Workload {
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(CALL_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
    code.extend_from_slice(&[0x4C, 0x8D, 0x15, 9, 0, 0, 0]); // lea r10, [rip+9]
    let loop_at = code.len();
    code.extend_from_slice(&[0x41, 0xFF, 0xD2]); // call r10
    code.extend_from_slice(&[0x83, 0xE9, 1]); // sub ecx, 1
    loop_backedge(&mut code, loop_at);
    code.push(0xF4); // hlt
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 1, 0xC3]); // helper: add rax, 1; ret
    Workload {
        name: "indirect-call-loop",
        code,
        instructions: 3 + CALL_ITERATIONS * 5 + 1,
        final_rax: CALL_ITERATIONS as u64,
        final_xmm: Vec::new(),
    }
}

fn polymorphic_loop() -> Workload {
    // Alternate two checked jump destinations from the same indirect site.
    // The target addresses have distinct RIP hash indices in the PE image.
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(COMPUTE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
    code.extend_from_slice(&[0x4C, 0x8D, 0x15, 22, 0, 0, 0]); // lea r10, target A at 36
    code.extend_from_slice(&[0x4C, 0x8D, 0x1D, 20, 0, 0, 0]); // lea r11, target B at 41
    let loop_at = code.len();
    code.extend_from_slice(&[0x4C, 0x89, 0xD3]); // mov rbx, r10
    code.extend_from_slice(&[0xF7, 0xC1, 1, 0, 0, 0]); // test ecx, 1
    code.extend_from_slice(&[0x49, 0x0F, 0x44, 0xDB]); // cmovz rbx, r11
    code.extend_from_slice(&[0xFF, 0xE3]); // jmp rbx
    // A: add eax, 1; jmp join. B: add eax, 2; jmp join.
    code.extend_from_slice(&[0x83, 0xC0, 1, 0xEB, 5, 0x83, 0xC0, 2, 0xEB, 0]);
    code.extend_from_slice(&[0x83, 0xE9, 1]); // join: sub ecx, 1
    loop_backedge(&mut code, loop_at);
    code.push(0xF4);
    Workload {
        name: "polymorphic-loop",
        code,
        instructions: 4 + COMPUTE_ITERATIONS * 8 + 1,
        final_rax: (COMPUTE_ITERATIONS * 3 / 2) as u64,
        final_xmm: Vec::new(),
    }
}

/// A synthetic CPU frame loop combining exact vector updates, two integer
/// accumulators and indirect calls. All frames have the same guest work.
fn frame_loop() -> Workload {
    let mut code = vec![0xB9]; // mov ecx, frames
    code.extend_from_slice(&(FRAME_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0xB8, 0, 0, 0x80, 0x3F]); // mov eax, 1.0 bits
    code.extend_from_slice(&[0x66, 0x0F, 0x6E, 0xC8]); // movd xmm1, eax
    code.extend_from_slice(&[0x0F, 0xC6, 0xC9, 0]); // shufps xmm1, xmm1, 0
    code.extend_from_slice(&[0x66, 0x0F, 0xEF, 0xC0]); // pxor xmm0, xmm0
    code.extend_from_slice(&[0x31, 0xC0, 0x31, 0xDB]); // xor eax, eax; xor ebx, ebx
    code.extend_from_slice(&[0x4C, 0x8D, 0x15, 19, 0, 0, 0]); // lea r10, update
    let frame_at = code.len();
    code.push(0xBA); // mov edx, updates per frame
    code.extend_from_slice(&(UPDATES_PER_FRAME as u32).to_le_bytes());
    let update_at = code.len();
    code.extend_from_slice(&[0x41, 0xFF, 0xD2, 0x83, 0xEA, 1]); // call r10; sub edx,1
    loop_backedge(&mut code, update_at);
    code.extend_from_slice(&[0x83, 0xE9, 1]); // sub ecx, 1
    loop_backedge(&mut code, frame_at);
    code.push(0xF4); // hlt
    // update: add rax,1; add rbx,2; add rax,3; add rbx,4; addps xmm0,xmm1; ret
    code.extend_from_slice(&[
        0x48, 0x83, 0xC0, 1, 0x48, 0x83, 0xC3, 2, 0x48, 0x83, 0xC0, 3, 0x48, 0x83, 0xC3, 4, 0x0F,
        0x58, 0xC1, 0xC3,
    ]);
    let updates = FRAME_ITERATIONS * UPDATES_PER_FRAME;
    let lanes = u128::from((updates as f32).to_bits()) * 0x0000_0001_0000_0001_0000_0001_0000_0001;
    Workload {
        name: "frame-loop",
        code,
        instructions: 8 + FRAME_ITERATIONS * (1 + UPDATES_PER_FRAME * 9 + 2) + 1,
        final_rax: (updates * 4) as u64,
        final_xmm: vec![(0, lanes), (1, 0x3F80_0000_3F80_0000_3F80_0000_3F80_0000)],
    }
}

/// Alternate between two CMP/Jcc successors that overwrite every arithmetic
/// flag at entry. Both branch targets execute the same number of times.
fn compare_loop() -> Workload {
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(COMPARE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[
        0x31, 0xc0, 0x31, 0xd2, // xor eax,eax; xor edx,edx
        0x83, 0xfa, 0, 0x74, 8, // L: cmp edx,0; je A
        0x83, 0xc2, 0xff, 0x83, 0xc0, 2, 0xeb, 6, // B: edx--; eax+=2; jmp join
        0x83, 0xc2, 1, 0x83, 0xc0, 1, // A: edx++; eax+=1
        0x83, 0xe9, 1, 0x75, 0xe8, 0xf4, // join: ecx--; jne L; hlt
    ]);
    let taken = COMPARE_ITERATIONS.div_ceil(2);
    let fallthrough = COMPARE_ITERATIONS / 2;
    Workload {
        name: "compare-loop",
        code,
        instructions: 4 + taken * 6 + fallthrough * 7,
        final_rax: (taken + fallthrough * 2) as u64,
        final_xmm: Vec::new(),
    }
}

/// Each iteration updates four dependent accumulators twice. The closed-form
/// sums of the successive integer sequences supply the independent gate.
fn register_cache_totals() -> [u64; 4] {
    let n = (2 * REGISTER_CACHE_ITERATIONS) as u64;
    [
        n,
        n * (n + 1) / 2,
        n * (n + 1) * (n + 2) / 6,
        n * (n + 1) * (n + 2) * (n + 3) / 24,
    ]
}

fn gpr_cache_loop() -> Workload {
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(REGISTER_CACHE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xC0, 0x31, 0xDB, 0x31, 0xD2, 0x45, 0x31, 0xC0]); // xor eax,ebx,edx,r8d individually
    let loop_at = code.len();
    for _ in 0..2 {
        // add rax,1; add rbx,rax; add rdx,rbx; add r8,rdx
        code.extend_from_slice(&[
            0x48, 0x83, 0xC0, 1, 0x48, 0x01, 0xC3, 0x48, 0x01, 0xDA, 0x49, 0x01, 0xD0,
        ]);
    }
    // Keep the terminal CMP/Jcc on a separate path from the active register
    // run, so this also checks that the deferred-flag path sees spilled state.
    code.extend_from_slice(&[0x83, 0xE9, 1, 0x83, 0xF9, 0]); // sub ecx,1; cmp ecx,0
    loop_backedge(&mut code, loop_at);
    code.push(0xF4);
    Workload {
        name: "gpr-cache-loop",
        code,
        instructions: 5 + REGISTER_CACHE_ITERATIONS * 11 + 1,
        final_rax: register_cache_totals()[0],
        final_xmm: Vec::new(),
    }
}

fn xmm_cache_loop() -> Workload {
    let mut code = vec![0xB9]; // mov ecx, iterations
    code.extend_from_slice(&(REGISTER_CACHE_ITERATIONS as u32).to_le_bytes());
    code.extend_from_slice(&[
        0xB8, 1, 0, 0, 0, 0x66, 0x0F, 0x6E, 0xE0, 0x66, 0x0F, 0x70, 0xE4, 0,
    ]); // mov eax,1; movd xmm4,eax; pshufd xmm4,xmm4,0
    for guest in 0..4u8 {
        code.extend_from_slice(&[0x66, 0x0F, 0xEF, 0xC0 | (guest << 3) | guest]); // pxor xmmN,xmmN
    }
    let loop_at = code.len();
    for _ in 0..2 {
        // paddd xmm0,xmm4; paddd xmm1,xmm0; paddd xmm2,xmm1; paddd xmm3,xmm2
        code.extend_from_slice(&[
            0x66, 0x0F, 0xFE, 0xC4, 0x66, 0x0F, 0xFE, 0xC8, 0x66, 0x0F, 0xFE, 0xD1, 0x66, 0x0F,
            0xFE, 0xDA,
        ]);
    }
    code.extend_from_slice(&[0x83, 0xE9, 1]); // sub ecx,1
    loop_backedge(&mut code, loop_at);
    code.extend_from_slice(&[0x66, 0x0F, 0x7E, 0xD8, 0xF4]); // movd eax,xmm3; hlt
    let totals = register_cache_totals();
    let mut final_xmm: Vec<_> = totals
        .into_iter()
        .enumerate()
        .map(|(guest, total)| {
            (
                guest,
                u128::from(total as u32) * 0x0000_0001_0000_0001_0000_0001_0000_0001,
            )
        })
        .collect();
    final_xmm.push((4, 0x0000_0001_0000_0001_0000_0001_0000_0001));
    Workload {
        name: "xmm-cache-loop",
        code,
        instructions: 8 + REGISTER_CACHE_ITERATIONS * 10 + 2,
        final_rax: u64::from(totals[3] as u32),
        final_xmm,
    }
}

fn workload(name: Option<&str>) -> Result<Workload, String> {
    match name.unwrap_or("add-chain") {
        "add-chain" => Ok(add_chain()),
        "branch-loop" => Ok(branch_loop()),
        "call-return-loop" => Ok(call_return_loop()),
        "checked-memory" => Ok(checked_memory()),
        "fp-loop" => Ok(fp_loop()),
        "crypto-loop" => Ok(crypto_loop()),
        "indirect-call-loop" => Ok(indirect_call_loop()),
        "frame-loop" => Ok(frame_loop()),
        "compare-loop" => Ok(compare_loop()),
        "gpr-cache-loop" => Ok(gpr_cache_loop()),
        "xmm-cache-loop" => Ok(xmm_cache_loop()),
        "polymorphic-loop" => Ok(polymorphic_loop()),
        other => Err(format!(
            "unknown workload `{other}`; expected add-chain, branch-loop, call-return-loop, checked-memory, fp-loop, crypto-loop, indirect-call-loop, polymorphic-loop, frame-loop, compare-loop, gpr-cache-loop or xmm-cache-loop"
        )),
    }
}

fn prepare(workload: &Workload, memory: &mut GuestMemory) {
    if workload.name == "checked-memory" {
        // Make every run prove that it wrote the buffer, even on a warm cache.
        memory
            .write_bytes(DATA_BASE, &[0xCC; MEMORY_ITERATIONS * 4])
            .unwrap();
    }
}

fn check(result: ExecutionResult, workload: &Workload, memory: &GuestMemory) {
    assert_eq!(result.exit_reason, ExitReason::Halt);
    assert_eq!(result.instructions_executed, workload.instructions);
    assert_eq!(result.final_state.get(Register::Rax), workload.final_rax);
    assert_eq!(result.final_state.get(Register::Rsp), STACK_TOP);
    for &(index, expected) in &workload.final_xmm {
        assert_eq!(result.final_state.xmm[index], expected, "XMM{index}");
    }
    if matches!(workload.name, "fp-loop" | "frame-loop") {
        assert_eq!(result.final_state.mxcsr.0, 0x1f80);
    }
    if matches!(
        workload.name,
        "call-return-loop" | "indirect-call-loop" | "fp-loop" | "crypto-loop" | "polymorphic-loop"
    ) {
        assert_eq!(result.final_state.get(Register::Rcx), 0);
    }
    if workload.name == "frame-loop" {
        assert_eq!(
            result.final_state.get(Register::Rbx),
            (FRAME_ITERATIONS * UPDATES_PER_FRAME * 6) as u64
        );
        assert_eq!(result.final_state.get(Register::Rcx), 0);
        assert_eq!(result.final_state.get(Register::Rdx), 0);
    }
    if workload.name == "compare-loop" {
        assert_eq!(result.final_state.get(Register::Rcx), 0);
        assert_eq!(result.final_state.get(Register::Rdx), 0);
        assert_eq!(
            result.final_state.flags,
            RFlags {
                zf: true,
                pf: true,
                ..Default::default()
            }
        );
    }
    if matches!(workload.name, "gpr-cache-loop" | "xmm-cache-loop") {
        assert_eq!(result.final_state.get(Register::Rcx), 0);
        assert_eq!(
            result.final_state.flags,
            RFlags {
                zf: true,
                pf: true,
                ..Default::default()
            }
        );
    }
    if workload.name == "gpr-cache-loop" {
        let totals = register_cache_totals();
        for (guest, expected) in [
            (Register::Rbx, totals[1]),
            (Register::Rdx, totals[2]),
            (Register::R8, totals[3]),
        ] {
            assert_eq!(result.final_state.get(guest), expected);
        }
    }
    if workload.name == "xmm-cache-loop" {
        assert_eq!(result.final_state.mxcsr.0, 0x1f80);
    }
    if workload.name == "checked-memory" {
        for index in 0..MEMORY_ITERATIONS {
            assert_eq!(
                memory.read_u32(DATA_BASE + 4 * index as u64).unwrap(),
                index as u32
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DispatchSample {
    cache_hits: usize,
    cache_misses: usize,
    blocks_invalidated: usize,
    dbt_dispatches: usize,
    links_followed: usize,
    flag_spills_elided: usize,
    native_branch_publications: usize,
    link_fallbacks: usize,
    service_calls: usize,
    interpreter_fallbacks: usize,
    rip_hash: RipHashMetrics,
}

impl DispatchSample {
    fn between(
        old: (DbtMetrics, LinkMetrics, usize, RipHashMetrics),
        new: (DbtMetrics, LinkMetrics, usize, RipHashMetrics),
    ) -> Self {
        Self {
            cache_hits: new.0.cache_hits - old.0.cache_hits,
            cache_misses: new.0.cache_misses - old.0.cache_misses,
            blocks_invalidated: new.0.blocks_invalidated - old.0.blocks_invalidated,
            dbt_dispatches: new.0.dbt_dispatches - old.0.dbt_dispatches,
            links_followed: new.1.links_followed - old.1.links_followed,
            flag_spills_elided: new.1.flag_spills_elided - old.1.flag_spills_elided,
            native_branch_publications: new.2 - old.2,
            link_fallbacks: new.1.link_fallbacks - old.1.link_fallbacks,
            service_calls: new.0.service_calls - old.0.service_calls,
            interpreter_fallbacks: new.0.interpreter_fallbacks - old.0.interpreter_fallbacks,
            rip_hash: RipHashMetrics {
                probes: new.3.probes - old.3.probes,
                followed: new.3.followed - old.3.followed,
                insertions: new.3.insertions - old.3.insertions,
                evictions: new.3.evictions - old.3.evictions,
            },
        }
    }

    fn cache_hit_rate(self) -> Option<f64> {
        let lookups = self.cache_hits + self.cache_misses;
        (lookups != 0).then(|| self.cache_hits as f64 / lookups as f64)
    }

    fn report(self, label: &str) {
        let rate = self
            .cache_hit_rate()
            .map_or_else(|| "n/a".to_owned(), |v| format!("{:.2}%", 100.0 * v));
        println!(
            "{label}: dispatcher cache hit rate {rate} ({}/{}), {} native dispatches, {} native links followed, {} native branch publications, {} link fallbacks, {} invalidations, {} services, {} shared-semantics instructions",
            self.cache_hits,
            self.cache_hits + self.cache_misses,
            self.dbt_dispatches,
            self.links_followed,
            self.native_branch_publications,
            self.link_fallbacks,
            self.blocks_invalidated,
            self.service_calls,
            self.interpreter_fallbacks
        );
        println!(
            "{label}: CMP flag writebacks elided {}",
            self.flag_spills_elided
        );
        println!(
            "{label}: RIP hash probes {}, followed {}, insertions {}, evictions {}",
            self.rip_hash.probes,
            self.rip_hash.followed,
            self.rip_hash.insertions,
            self.rip_hash.evictions
        );
    }

    fn json(self) -> String {
        json_object(&[
            ("cache_hits", self.cache_hits.to_string()),
            ("cache_misses", self.cache_misses.to_string()),
            (
                "cache_hit_rate",
                json_option(self.cache_hit_rate(), json_f64),
            ),
            ("blocks_invalidated", self.blocks_invalidated.to_string()),
            ("dbt_dispatches", self.dbt_dispatches.to_string()),
            ("links_followed", self.links_followed.to_string()),
            ("flag_spills_elided", self.flag_spills_elided.to_string()),
            (
                "native_branch_publications",
                self.native_branch_publications.to_string(),
            ),
            ("link_fallbacks", self.link_fallbacks.to_string()),
            ("service_calls", self.service_calls.to_string()),
            (
                "interpreter_fallbacks",
                self.interpreter_fallbacks.to_string(),
            ),
            ("rip_hash_probes", self.rip_hash.probes.to_string()),
            ("rip_hash_followed", self.rip_hash.followed.to_string()),
            ("rip_hash_insertions", self.rip_hash.insertions.to_string()),
            ("rip_hash_evictions", self.rip_hash.evictions.to_string()),
        ])
    }
}

/// One separate instrumented execution, with nested translation timing kept
/// distinct from the enclosing selection time. Native dispatch includes helpers.
fn profile_json(before: DbtProfileSnapshot, after: DbtProfileSnapshot) -> String {
    json_object(&[
        (
            "block_selection_ns",
            (after.block_selection_ns - before.block_selection_ns).to_string(),
        ),
        (
            "translation_ns",
            (after.translation_ns - before.translation_ns).to_string(),
        ),
        (
            "decode_ns",
            (after.decode_ns - before.decode_ns).to_string(),
        ),
        (
            "codegen_ns",
            (after.codegen_ns - before.codegen_ns).to_string(),
        ),
        (
            "jit_publish_ns",
            (after.jit_publish_ns - before.jit_publish_ns).to_string(),
        ),
        (
            "native_dispatch_ns",
            (after.dispatch_ns - before.dispatch_ns).to_string(),
        ),
        (
            "guest_memory_helper_calls",
            (after.guest_memory_helper_calls - before.guest_memory_helper_calls).to_string(),
        ),
        (
            "verified_cache_bytes",
            (after.verified_cache_bytes - before.verified_cache_bytes).to_string(),
        ),
        (
            "code_cache_used_bytes",
            after.code_cache_used_bytes.to_string(),
        ),
        (
            "code_cache_capacity_bytes",
            after.code_cache_capacity_bytes.to_string(),
        ),
    ])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LinkMode {
    Off,
    Indirect,
    Native,
    Predicted,
    Hash,
}

impl LinkMode {
    fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Indirect => "on",
            Self::Native => "native",
            Self::Predicted => "predicted",
            Self::Hash => "hash",
        }
    }

    fn linking(self) -> bool {
        self != Self::Off
    }

    fn engine(self) -> DbtEngine {
        const CAPACITY: usize = 4 * 1024 * 1024;
        let mut engine = match self {
            Self::Native => DbtEngine::new_with_native_branch_publication(CAPACITY).unwrap(),
            Self::Predicted => DbtEngine::new_with_return_stack_prediction(CAPACITY).unwrap(),
            Self::Hash => DbtEngine::new_with_rip_hash_prediction(CAPACITY).unwrap(),
            _ => DbtEngine::new(CAPACITY).unwrap(),
        };
        engine.set_block_linking(self.linking());
        engine
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LinkSelection {
    Single(LinkMode),
    OffOn,
    IndirectNative,
    IndirectPredicted,
    PredictedHash,
}

impl LinkSelection {
    fn paired(self) -> bool {
        !matches!(self, Self::Single(_))
    }
}

struct RunDetails {
    mode: LinkMode,
    paired: bool,
    cold: DispatchSample,
    warm: DispatchSample,
    profile: Option<String>,
}

impl RunDetails {
    fn json(&self) -> String {
        json_object(&[
            ("block_linking", self.mode.linking().to_string()),
            (
                "native_branch_publication",
                (self.mode == LinkMode::Native).to_string(),
            ),
            (
                "return_prediction",
                matches!(self.mode, LinkMode::Predicted | LinkMode::Hash).to_string(),
            ),
            (
                "rip_hash_prediction",
                (self.mode == LinkMode::Hash).to_string(),
            ),
            ("paired_sampling", self.paired.to_string()),
            ("cold", self.cold.json()),
            ("warm", self.warm.json()),
            (
                "profile",
                self.profile.clone().unwrap_or_else(|| "null".to_owned()),
            ),
        ])
    }
}

fn profile_workload(
    workload: &Workload,
    memory: &mut GuestMemory,
    initial_cpu: &CpuState,
    mode: LinkMode,
) -> String {
    let mut dbt = mode.engine();
    dbt.set_profiling(true);
    let initial = dbt.profile();
    prepare(workload, memory);
    let result = dbt.run(&mut initial_cpu.clone(), memory, BUDGET);
    check(result, workload, memory);
    let cold = dbt.profile();
    assert!(cold.translations > 0);
    if mode == LinkMode::Native && matches!(workload.name, "call-return-loop" | "branch-loop") {
        assert!(dbt.native_branch_publications() > 0);
    }
    assert_eq!(dbt.metrics.blocks_invalidated, 0);
    prepare(workload, memory);
    let result = dbt.run(&mut initial_cpu.clone(), memory, BUDGET);
    check(result, workload, memory);
    let warm = dbt.profile();
    assert_eq!(warm.translations, cold.translations);
    assert_eq!(dbt.metrics.blocks_invalidated, 0);
    assert_eq!(dbt.metrics.service_calls, 0);
    if !mode.linking() {
        assert_eq!(dbt.link_metrics.links_followed, 0);
    }
    if mode != LinkMode::Native {
        assert_eq!(dbt.native_branch_publications(), 0);
    }
    json_object(&[
        ("cold", profile_json(initial, cold)),
        ("warm", profile_json(cold, warm)),
    ])
}

// This compares all bytes emitted during the cold run with the complete input
// fixture, not individual instruction encodings or the live code-cache size.
// Host addresses in emitted code can make byte counts vary across runs.
fn code_size_line(guest_bytes: usize, native_bytes: usize) -> String {
    if guest_bytes == 0 {
        return format!(
            "Last measured cold DBT code size: {native_bytes} emitted native bytes; empty guest fixture (ratio unavailable)"
        );
    }
    let ratio = native_bytes as f64 / guest_bytes as f64;
    format!(
        "Last measured cold DBT code size: {guest_bytes} guest fixture bytes, {native_bytes} emitted native bytes ({ratio:.2}x); includes block overhead and any retranslations"
    )
}

fn percentile(sorted: &[Duration], fraction: f64) -> Duration {
    // Interpolate between adjacent values at rank (n - 1) * fraction.
    let rank = (sorted.len() - 1) as f64 * fraction;
    let lower = sorted[rank.floor() as usize];
    let upper = sorted[rank.ceil() as usize];
    lower + (upper - lower).mul_f64(rank.fract())
}

/// Order statistics of one timing series, shared by the text and JSON reports.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Summary {
    samples: usize,
    median: Duration,
    min: Duration,
    max: Duration,
    p95: Duration,
    p99: Duration,
    iqr: Duration,
    mips: f64,
}

fn summarize(samples: &mut [Duration], guest_instructions: usize) -> Summary {
    samples.sort_unstable();
    let median = percentile(samples, 0.50);
    Summary {
        samples: samples.len(),
        median,
        min: samples[0],
        max: samples[samples.len() - 1],
        p95: percentile(samples, 0.95),
        p99: percentile(samples, 0.99),
        iqr: percentile(samples, 0.75) - percentile(samples, 0.25),
        mips: guest_instructions as f64 / median.as_secs_f64() / 1_000_000.0,
    }
}

fn report_line(label: &str, s: &Summary) -> String {
    format!(
        "{label}: {} samples, median {:?}, min {:?}, max {:?}, p95 {:?}, p99 {:?}, IQR {:?}, median {:.2} MIPS",
        s.samples, s.median, s.min, s.max, s.p95, s.p99, s.iqr, s.mips
    )
}

/// Facts about the run that are not timings. `None` means the benchmark could not
/// determine the value.
struct RunInfo {
    unix_time: Option<u64>,
    cpu: Option<String>,
    os: &'static str,
    os_version: Option<String>,
    arch: &'static str,
    revision: Option<String>,
    dirty: Option<bool>,
    debug_assertions: bool,
    build_label: Option<String>,
    guest_code_bytes: usize,
    warmup: usize,
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn run_info(guest_code_bytes: usize, warmup: usize) -> RunInfo {
    let non_empty = |value: Option<String>| value.filter(|v| !v.is_empty());
    RunInfo {
        unix_time: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs()),
        cpu: non_empty(command_output(
            "sysctl",
            &["-n", "machdep.cpu.brand_string"],
        )),
        os: std::env::consts::OS,
        os_version: non_empty(command_output("sw_vers", &["-productVersion"])),
        arch: std::env::consts::ARCH,
        revision: non_empty(command_output("git", &["rev-parse", "HEAD"])),
        dirty: command_output("git", &["status", "--porcelain", "--untracked-files=no"])
            .map(|status| !status.is_empty()),
        debug_assertions: cfg!(debug_assertions),
        build_label: non_empty(std::env::var("XENORA_DBT_BENCH_BUILD_LABEL").ok()),
        guest_code_bytes,
        warmup,
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_option<T>(value: Option<T>, render: impl FnOnce(T) -> String) -> String {
    value.map_or_else(|| "null".to_owned(), render)
}

/// JSON has no infinity or NaN, so a non-finite rate (a zero median) is `null`.
fn json_f64(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_owned()
    }
}

fn json_object(fields: &[(&str, String)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(key, value)| format!("{}:{value}", json_string(key)))
        .collect();
    format!("{{{}}}", body.join(","))
}

fn json_summary(s: &Summary) -> String {
    json_object(&[
        ("samples", s.samples.to_string()),
        ("median_ns", s.median.as_nanos().to_string()),
        ("min_ns", s.min.as_nanos().to_string()),
        ("max_ns", s.max.as_nanos().to_string()),
        ("p95_ns", s.p95.as_nanos().to_string()),
        ("p99_ns", s.p99.as_nanos().to_string()),
        ("iqr_ns", s.iqr.as_nanos().to_string()),
        ("median_mips", json_f64(s.mips)),
    ])
}

/// Divide the complete measured run (including setup) by its frame count.
fn median_ns_per_frame(summary: &Summary) -> f64 {
    summary.median.as_nanos() as f64 / FRAME_ITERATIONS as f64
}

fn json_document(
    info: &RunInfo,
    workload: &Workload,
    interpreter: &Summary,
    cold: &Summary,
    warm: &Summary,
    metrics: &DbtMetrics,
    details: Option<&RunDetails>,
) -> String {
    let string = |value: &String| json_string(value);
    let mut fields = vec![
        ("format_version", "1".to_owned()),
        ("benchmark", json_string("dbt_bench")),
        ("unix_time", json_option(info.unix_time, |t| t.to_string())),
        (
            "host",
            json_object(&[
                ("cpu", json_option(info.cpu.as_ref(), string)),
                ("os", json_string(info.os)),
                ("os_version", json_option(info.os_version.as_ref(), string)),
                ("arch", json_string(info.arch)),
            ]),
        ),
        (
            "source",
            json_object(&[
                ("revision", json_option(info.revision.as_ref(), string)),
                ("dirty", json_option(info.dirty, |d| d.to_string())),
            ]),
        ),
        (
            "build",
            json_object(&[
                ("debug_assertions", info.debug_assertions.to_string()),
                ("label", json_option(info.build_label.as_ref(), string)),
            ]),
        ),
        (
            "workload",
            json_object(&[
                ("name", json_string(workload.name)),
                ("guest_instructions", workload.instructions.to_string()),
                ("guest_code_bytes", info.guest_code_bytes.to_string()),
                ("instruction_budget", BUDGET.to_string()),
                ("warmup_rounds", info.warmup.to_string()),
            ]),
        ),
        (
            "timings",
            json_object(&[
                ("interpreter", json_summary(interpreter)),
                ("cold_dbt", json_summary(cold)),
                ("warm_dbt", json_summary(warm)),
            ]),
        ),
        (
            "cold_dbt_metrics",
            json_object(&[
                ("blocks_compiled", metrics.blocks_compiled.to_string()),
                ("cache_hits", metrics.cache_hits.to_string()),
                ("cache_misses", metrics.cache_misses.to_string()),
                (
                    "native_bytes_emitted",
                    metrics.native_bytes_emitted.to_string(),
                ),
                ("dbt_dispatches", metrics.dbt_dispatches.to_string()),
                (
                    "instructions_executed",
                    metrics.instructions_executed.to_string(),
                ),
                (
                    "interpreter_fallbacks",
                    metrics.interpreter_fallbacks.to_string(),
                ),
                ("service_calls", metrics.service_calls.to_string()),
            ]),
        ),
    ];
    if let Some(details) = details {
        fields.push(("dispatch_details", details.json()));
    }
    if workload.name == "frame-loop" {
        let frames = FRAME_ITERATIONS as f64;
        fields.push((
            "frame_loop",
            json_object(&[
                ("frames", FRAME_ITERATIONS.to_string()),
                ("updates_per_frame", UPDATES_PER_FRAME.to_string()),
                (
                    "interpreter_ns_per_frame",
                    json_f64(median_ns_per_frame(interpreter)),
                ),
                ("cold_dbt_ns_per_frame", json_f64(median_ns_per_frame(cold))),
                ("warm_dbt_ns_per_frame", json_f64(median_ns_per_frame(warm))),
                (
                    "cold_dispatches_per_frame",
                    json_f64(metrics.dbt_dispatches as f64 / frames),
                ),
                (
                    "warm_dispatches_per_frame",
                    json_option(details, |d| json_f64(d.warm.dbt_dispatches as f64 / frames)),
                ),
            ]),
        ));
    }
    json_object(&fields)
}

/// A parsed JSON value. Numbers keep their source text, so integers compare exactly.
#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// The value at a dotted path such as `host.cpu`, if every step is an object key.
    fn get(&self, path: &str) -> Option<&Json> {
        path.split('.').try_fold(self, |value, key| match value {
            Json::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        })
    }
}

const MAX_JSON_DEPTH: usize = 32;

/// Reads one JSON document (RFC 8259) and rejects anything after it.
fn parse_json(text: &str) -> Result<Json, String> {
    let mut reader = JsonReader {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let value = reader.value(0)?;
    reader.skip_whitespace();
    if reader.pos != reader.bytes.len() {
        return reader.error("unexpected data after the document");
    }
    Ok(value)
}

struct JsonReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl JsonReader<'_> {
    fn error<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.pos))
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            self.error(&format!("expected '{}'", byte as char))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_JSON_DEPTH {
            return self.error("nesting too deep");
        }
        self.skip_whitespace();
        match self.peek() {
            None => self.error("unexpected end of input"),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => self.error("unexpected character"),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else {
            self.error("invalid literal")
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return self.error("expected ',' or ']'"),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.expect(b'{')?;
        let mut fields: Vec<(String, Json)> = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(fields));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            if fields.iter().any(|(k, _)| *k == key) {
                return self.error(&format!("duplicate key `{key}`"));
            }
            self.skip_whitespace();
            self.expect(b':')?;
            let value = self.value(depth + 1)?;
            fields.push((key, value));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(fields));
                }
                _ => return self.error("expected ',' or '}'"),
            }
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return self.error("invalid number"),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.digits() == 0 {
                return self.error("invalid number");
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return self.error("invalid number");
            }
        }
        // Only ASCII digits and signs were consumed.
        Ok(Json::Number(
            String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned(),
        ))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.bytes.get(self.pos..self.pos + 4);
        let value = digits
            .and_then(|d| std::str::from_utf8(d).ok())
            .and_then(|d| u32::from_str_radix(d, 16).ok());
        match value {
            Some(value) if digits.is_some_and(|d| d.iter().all(u8::is_ascii_hexdigit)) => {
                self.pos += 4;
                Ok(value)
            }
            _ => self.error("invalid \\u escape"),
        }
    }

    fn unicode_escape(&mut self) -> Result<char, String> {
        let first = self.hex4()?;
        let code = match first {
            0xD800..=0xDBFF => {
                if !self.bytes[self.pos..].starts_with(b"\\u") {
                    return self.error("unpaired surrogate");
                }
                self.pos += 2;
                let second = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    return self.error("unpaired surrogate");
                }
                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
            }
            0xDC00..=0xDFFF => return self.error("unpaired surrogate"),
            code => code,
        };
        char::from_u32(code).map_or_else(|| self.error("invalid code point"), Ok)
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            // Copy the run up to the next quote, backslash or control byte. Those
            // are ASCII, so the run never ends inside a multi-byte character.
            let start = self.pos;
            while matches!(self.peek(), Some(b) if b != b'"' && b != b'\\' && b >= 0x20) {
                self.pos += 1;
            }
            match std::str::from_utf8(&self.bytes[start..self.pos]) {
                Ok(run) => out.push_str(run),
                Err(_) => return self.error("invalid UTF-8"),
            }
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let escaped = self.peek();
                    self.pos += 1;
                    out.push(match escaped {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => self.unicode_escape()?,
                        _ => {
                            self.pos -= 1;
                            return self.error("invalid escape");
                        }
                    });
                }
                Some(_) => return self.error("control character in string"),
                None => return self.error("unterminated string"),
            }
        }
    }
}

/// Fields that must be equal for two runs to be compared. A field listed in
/// `OPTIONAL_FIELDS` counts as `null` when a document does not have it.
const MATCHING_FIELDS: [&str; 15] = [
    "format_version",
    "benchmark",
    "host.cpu",
    "host.os",
    "host.arch",
    "build.debug_assertions",
    "build.label",
    "workload.name",
    "workload.guest_instructions",
    "workload.guest_code_bytes",
    "workload.instruction_budget",
    "workload.warmup_rounds",
    "timings.interpreter.samples",
    "timings.cold_dbt.samples",
    "timings.warm_dbt.samples",
];

/// Older version 1 documents predate the build label.
const OPTIONAL_FIELDS: [&str; 1] = ["build.label"];

/// Host fields that must be known: two unknown CPUs are not the same CPU.
const KNOWN_FIELDS: [&str; 3] = ["host.cpu", "host.os", "host.arch"];

const SERIES: [(&str, &str); 3] = [
    ("interpreter", "Interpreter"),
    ("cold_dbt", "Cold DBT"),
    ("warm_dbt", "Warm DBT"),
];

const COUNTERS: [&str; 8] = [
    "blocks_compiled",
    "cache_hits",
    "cache_misses",
    "native_bytes_emitted",
    "dbt_dispatches",
    "instructions_executed",
    "interpreter_fallbacks",
    "service_calls",
];

fn field<'a>(doc: &'a Json, path: &str) -> Result<&'a Json, String> {
    match doc.get(path) {
        Some(value) => Ok(value),
        None if OPTIONAL_FIELDS.contains(&path) => Ok(&Json::Null),
        None => Err(format!("missing field `{path}`")),
    }
}

fn integer(doc: &Json, path: &str) -> Result<u128, String> {
    match field(doc, path)? {
        Json::Number(text) => text
            .parse()
            .map_err(|_| format!("`{path}` is not a non-negative integer")),
        _ => Err(format!("`{path}` is not a number")),
    }
}

fn text(doc: &Json, path: &str) -> String {
    match doc.get(path) {
        Some(Json::String(value)) => value.clone(),
        Some(Json::Bool(value)) => value.to_string(),
        Some(Json::Number(value)) => value.clone(),
        // The build label is optional, so its absence is not an unknown value.
        _ if OPTIONAL_FIELDS.contains(&path) => "none".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn duration(ns: u128) -> Duration {
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

fn change(before: u128, after: u128) -> String {
    if before == 0 {
        return "n/a".to_owned();
    }
    format!(
        "{:+.2}%",
        (after as f64 - before as f64) / before as f64 * 100.0
    )
}

fn source(doc: &Json) -> String {
    let dirty = match doc.get("source.dirty") {
        Some(Json::Bool(true)) => " with local changes",
        Some(Json::Bool(false)) => "",
        _ => ", local changes unknown",
    };
    format!("{}{dirty}", text(doc, "source.revision"))
}

/// Compares two exported documents. Returns the report lines, or why the runs
/// cannot be compared.
fn compare_documents(baseline: &Json, candidate: &Json) -> Result<Vec<String>, String> {
    for doc in [baseline, candidate] {
        if field(doc, "format_version")? != &Json::Number("1".to_owned()) {
            return Err("only format version 1 is supported".to_owned());
        }
    }
    for path in KNOWN_FIELDS {
        for (name, doc) in [("baseline", baseline), ("candidate", candidate)] {
            if field(doc, path)? == &Json::Null {
                return Err(format!(
                    "`{path}` is unknown in the {name}, so the hosts cannot be shown to match"
                ));
            }
        }
    }
    for path in MATCHING_FIELDS {
        if field(baseline, path)? != field(candidate, path)? {
            return Err(format!(
                "`{path}` differs: baseline {}, candidate {}",
                text(baseline, path),
                text(candidate, path)
            ));
        }
    }

    let frame_count = if text(baseline, "workload.name") == "frame-loop" {
        for path in ["frame_loop.frames", "frame_loop.updates_per_frame"] {
            let before = integer(baseline, path)?;
            let after = integer(candidate, path)?;
            if before == 0 || before != after {
                return Err(format!(
                    "`{path}` must be positive and match: baseline {before}, candidate {after}"
                ));
            }
        }
        Some(integer(baseline, "frame_loop.frames")? as f64)
    } else {
        None
    };
    let mut lines = vec![
        format!("Baseline:  {}", source(baseline)),
        format!("Candidate: {}", source(candidate)),
        format!(
            "Host: {}, {} {}; debug assertions {}; build label {}",
            text(baseline, "host.cpu"),
            text(baseline, "host.os"),
            text(baseline, "host.arch"),
            text(baseline, "build.debug_assertions"),
            text(baseline, "build.label"),
        ),
    ];
    let link_mode = |doc: &Json| match doc.get("dispatch_details.block_linking") {
        Some(Json::Bool(true)) => "on",
        Some(Json::Bool(false)) => "off",
        _ => "unknown",
    };
    if baseline.get("dispatch_details").is_some() || candidate.get("dispatch_details").is_some() {
        lines.push(format!(
            "Block linking: {} -> {}",
            link_mode(baseline),
            link_mode(candidate)
        ));
    }
    let publication = |doc: &Json| match doc.get("dispatch_details.native_branch_publication") {
        Some(Json::Bool(true)) => "on",
        Some(Json::Bool(false)) => "off",
        _ => "unknown",
    };
    if baseline
        .get("dispatch_details.native_branch_publication")
        .is_some()
        || candidate
            .get("dispatch_details.native_branch_publication")
            .is_some()
    {
        lines.push(format!(
            "Native branch publication: {} -> {}",
            publication(baseline),
            publication(candidate)
        ));
    }
    let prediction = |doc: &Json| match doc.get("dispatch_details.return_prediction") {
        Some(Json::Bool(true)) => "on",
        Some(Json::Bool(false)) => "off",
        _ => "unknown",
    };
    if baseline.get("dispatch_details.return_prediction").is_some()
        || candidate
            .get("dispatch_details.return_prediction")
            .is_some()
    {
        lines.push(format!(
            "Return and indirect prediction: {} -> {}",
            prediction(baseline),
            prediction(candidate)
        ));
    }
    let hash = |doc: &Json| match doc.get("dispatch_details.rip_hash_prediction") {
        Some(Json::Bool(true)) => "on",
        Some(Json::Bool(false)) => "off",
        _ => "unknown",
    };
    if baseline
        .get("dispatch_details.rip_hash_prediction")
        .is_some()
        || candidate
            .get("dispatch_details.rip_hash_prediction")
            .is_some()
    {
        lines.push(format!(
            "RIP hash prediction: {} -> {}",
            hash(baseline),
            hash(candidate)
        ));
    }
    let sampling = |doc: &Json| match doc.get("dispatch_details.paired_sampling") {
        Some(Json::Bool(true)) => "paired-alternating",
        Some(Json::Bool(false)) => "single-mode",
        _ => "unknown",
    };
    if baseline.get("dispatch_details.paired_sampling").is_some()
        || candidate.get("dispatch_details.paired_sampling").is_some()
    {
        lines.push(format!(
            "Sampling: {} -> {}",
            sampling(baseline),
            sampling(candidate)
        ));
    }
    if field(baseline, "host.os_version")? != field(candidate, "host.os_version")? {
        lines.push(format!(
            "Note: OS version differs: baseline {}, candidate {}",
            text(baseline, "host.os_version"),
            text(candidate, "host.os_version")
        ));
    }
    for (key, label) in SERIES {
        let path = |stat: &str| format!("timings.{key}.{stat}");
        let before = integer(baseline, &path("median_ns"))?;
        let after = integer(candidate, &path("median_ns"))?;
        let spread = integer(baseline, &path("iqr_ns"))?.max(integer(candidate, &path("iqr_ns"))?);
        let verdict = if before.abs_diff(after) > spread {
            "larger than"
        } else {
            "within"
        };
        lines.push(format!(
            "{label}: median {:?} -> {:?} ({}), {verdict} the larger IQR {:?}",
            duration(before),
            duration(after),
            change(before, after),
            duration(spread)
        ));
        if let Some(frames) = frame_count {
            lines.push(format!("{label}: average per synthetic frame {:.1} -> {:.1} ns (median sample including setup)", before as f64 / frames, after as f64 / frames));
        }
    }
    let mut counters_changed = false;
    for counter in COUNTERS {
        let path = format!("cold_dbt_metrics.{counter}");
        let (before, after) = (integer(baseline, &path)?, integer(candidate, &path)?);
        if before != after {
            counters_changed = true;
            lines.push(format!(
                "Cold DBT {counter}: {before} -> {after} ({})",
                change(before, after)
            ));
        }
    }
    if !counters_changed {
        lines.push("Cold DBT core counters are identical".to_owned());
    }
    if baseline.get("dispatch_details").is_some() && candidate.get("dispatch_details").is_some() {
        let warm =
            |doc: &Json, counter: &str| integer(doc, &format!("dispatch_details.warm.{counter}"));
        let hits_before = warm(baseline, "cache_hits")?;
        let hits_after = warm(candidate, "cache_hits")?;
        let lookups_before = hits_before
            .checked_add(warm(baseline, "cache_misses")?)
            .ok_or("warm cache lookup count overflow")?;
        let lookups_after = hits_after
            .checked_add(warm(candidate, "cache_misses")?)
            .ok_or("warm cache lookup count overflow")?;
        lines.push(format!("Warm dispatcher cache hits / lookups: {hits_before}/{lookups_before} -> {hits_after}/{lookups_after}"));
        for counter in [
            "dbt_dispatches",
            "links_followed",
            "link_fallbacks",
            "blocks_invalidated",
            "service_calls",
            "interpreter_fallbacks",
        ] {
            let before = warm(baseline, counter)?;
            let after = warm(candidate, counter)?;
            lines.push(format!("Warm DBT {counter}: {before} -> {after}"));
        }
    }
    for (phase, label) in [("cold", "Cold"), ("warm", "Warm")] {
        for (counter, name) in [
            ("native_branch_publications", "native branch publications"),
            ("flag_spills_elided", "CMP flag writebacks elided"),
            ("rip_hash_probes", "RIP hash probes"),
            ("rip_hash_followed", "RIP hash followed"),
            ("rip_hash_insertions", "RIP hash insertions"),
            ("rip_hash_evictions", "RIP hash evictions"),
        ] {
            let path = format!("dispatch_details.{phase}.{counter}");
            if baseline.get(&path).is_some() || candidate.get(&path).is_some() {
                let count = |doc: &Json| -> Result<String, String> {
                    if doc.get(&path).is_some() {
                        Ok(integer(doc, &path)?.to_string())
                    } else {
                        Ok("unknown".to_owned())
                    }
                };
                lines.push(format!(
                    "{label} DBT {name}: {} -> {}",
                    count(baseline)?,
                    count(candidate)?
                ));
            }
        }
    }
    Ok(lines)
}

fn compare_files(spec: &str) -> Result<Vec<String>, String> {
    let (baseline, candidate) = spec
        .split_once(',')
        .ok_or("expected <baseline.json>,<candidate.json>")?;
    let read = |path: &str| {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        parse_json(&text).map_err(|e| format!("{path}: {e}"))
    };
    compare_documents(&read(baseline)?, &read(candidate)?)
}

struct BenchSamples {
    paired: bool,
    interpreter: Vec<Duration>,
    cold: Vec<Duration>,
    warm: Vec<Duration>,
    last_metrics: Option<(DbtMetrics, DispatchSample, DispatchSample)>,
}

impl BenchSamples {
    fn new(sample_count: usize, paired: bool) -> Self {
        Self {
            paired,
            interpreter: Vec::with_capacity(sample_count),
            cold: Vec::with_capacity(sample_count),
            warm: Vec::with_capacity(sample_count),
            last_metrics: None,
        }
    }
}

fn bench_dbt_hot_loop(
    workload: &Workload,
    memory: &mut GuestMemory,
    initial_cpu: &CpuState,
    mode: LinkMode,
    record: bool,
    samples: &mut BenchSamples,
) {
    prepare(workload, memory);
    let mut interp = Interpreter::new(initial_cpu.clone(), memory, BUDGET);
    let start = Instant::now();
    let result = black_box(interp.run());
    let interpreter_time = start.elapsed();
    check(result, workload, memory);

    let mut dbt = mode.engine();
    prepare(workload, memory);
    let mut cpu = initial_cpu.clone();
    let start = Instant::now();
    let result = black_box(dbt.run(&mut cpu, memory, BUDGET));
    let cold_time = start.elapsed();
    check(result, workload, memory);
    assert!(dbt.metrics.blocks_compiled > 0);
    assert_eq!(dbt.metrics.blocks_invalidated, 0);
    assert_eq!(dbt.metrics.instructions_executed, workload.instructions);
    assert_eq!(dbt.metrics.cache_misses, dbt.metrics.blocks_compiled);
    let metrics = dbt.metrics;
    let cold_counts = (
        metrics,
        dbt.link_metrics,
        dbt.native_branch_publications(),
        dbt.rip_hash_metrics,
    );

    prepare(workload, memory);
    let mut cpu = initial_cpu.clone();
    let start = Instant::now();
    let result = black_box(dbt.run(&mut cpu, memory, BUDGET));
    let warm_time = start.elapsed();
    check(result, workload, memory);
    assert_eq!(dbt.metrics.blocks_compiled, metrics.blocks_compiled);
    assert_eq!(
        dbt.metrics.instructions_executed - metrics.instructions_executed,
        workload.instructions
    );
    assert_eq!(dbt.metrics.blocks_invalidated, 0);
    assert_eq!(dbt.metrics.service_calls, 0);
    if !mode.linking() {
        assert_eq!(dbt.link_metrics.links_followed, 0);
        assert_eq!(dbt.link_metrics.flag_spills_elided, 0);
    }
    if workload.name == "compare-loop" && mode.linking() {
        assert!(dbt.link_metrics.flag_spills_elided > cold_counts.1.flag_spills_elided);
    }
    if mode != LinkMode::Native {
        assert_eq!(dbt.native_branch_publications(), 0);
    }
    if matches!(
        workload.name,
        "call-return-loop"
            | "branch-loop"
            | "indirect-call-loop"
            | "polymorphic-loop"
            | "compare-loop"
            | "gpr-cache-loop"
            | "xmm-cache-loop"
    ) {
        assert_eq!(dbt.metrics.interpreter_fallbacks, 0);
        if mode.linking() {
            assert!(dbt.link_metrics.links_followed > cold_counts.1.links_followed);
        }
        if mode == LinkMode::Native {
            assert!(cold_counts.2 > 0);
        }
    }
    if mode == LinkMode::Hash && workload.name == "polymorphic-loop" {
        assert!(cold_counts.3.followed > 0);
        assert!(dbt.rip_hash_metrics.followed > cold_counts.3.followed);
    }
    assert!(dbt.metrics.cache_hits > metrics.cache_hits);
    assert_eq!(dbt.metrics.cache_misses, metrics.cache_misses);

    if record {
        samples.interpreter.push(interpreter_time);
        samples.cold.push(cold_time);
        samples.warm.push(warm_time);
        samples.last_metrics = Some((
            metrics,
            DispatchSample::between(Default::default(), cold_counts),
            DispatchSample::between(
                cold_counts,
                (
                    dbt.metrics,
                    dbt.link_metrics,
                    dbt.native_branch_publications(),
                    dbt.rip_hash_metrics,
                ),
            ),
        ));
    }
}

/// Both modes run the complete round before advancing to the next round.
fn linking_order(selection: LinkSelection, round: usize) -> &'static [LinkMode] {
    use LinkMode::{Hash, Indirect, Native, Off, Predicted};
    match selection {
        LinkSelection::Single(Off) => &[Off],
        LinkSelection::Single(Indirect) => &[Indirect],
        LinkSelection::Single(Native) => &[Native],
        LinkSelection::Single(Predicted) => &[Predicted],
        LinkSelection::Single(Hash) => &[Hash],
        LinkSelection::OffOn if round.is_multiple_of(2) => &[Off, Indirect],
        LinkSelection::OffOn => &[Indirect, Off],
        LinkSelection::IndirectNative if round.is_multiple_of(2) => &[Indirect, Native],
        LinkSelection::IndirectNative => &[Native, Indirect],
        LinkSelection::IndirectPredicted if round.is_multiple_of(2) => &[Indirect, Predicted],
        LinkSelection::IndirectPredicted => &[Predicted, Indirect],
        LinkSelection::PredictedHash if round.is_multiple_of(2) => &[Predicted, Hash],
        LinkSelection::PredictedHash => &[Hash, Predicted],
    }
}

fn bench_dispatch_chaining(
    workload: &Workload,
    memory: &mut GuestMemory,
    initial_cpu: &CpuState,
    selection: LinkSelection,
    warmup_count: usize,
    sample_count: usize,
) -> [BenchSamples; 5] {
    let mut samples = std::array::from_fn(|_| BenchSamples::new(sample_count, selection.paired()));
    for (round, record) in std::iter::repeat_n(false, warmup_count)
        .chain(std::iter::repeat_n(true, sample_count))
        .enumerate()
    {
        for &mode in linking_order(selection, round) {
            bench_dbt_hot_loop(
                workload,
                memory,
                initial_cpu,
                mode,
                record,
                &mut samples[mode as usize],
            );
        }
    }
    samples
}

fn export_path(path: &std::ffi::OsStr, paired: bool, mode: LinkMode) -> std::ffi::OsString {
    let mut path = path.to_os_string();
    if paired {
        path.push(format!(".{}.json", mode.label()));
    }
    path
}

fn report_samples(
    samples: &mut BenchSamples,
    workload: &Workload,
    memory: &mut GuestMemory,
    initial_cpu: &CpuState,
    mode: LinkMode,
    profiling: bool,
    export: Option<(&RunInfo, &std::ffi::OsStr)>,
) {
    println!(
        "Block linking: {}",
        if mode.linking() { "on" } else { "off" }
    );
    println!(
        "Native branch publication: {}",
        if mode == LinkMode::Native {
            "on"
        } else {
            "off"
        }
    );
    println!(
        "Return and indirect prediction: {}",
        if matches!(mode, LinkMode::Predicted | LinkMode::Hash) {
            "on"
        } else {
            "off"
        }
    );
    println!(
        "RIP hash prediction: {}",
        if mode == LinkMode::Hash { "on" } else { "off" }
    );
    let interpreter = summarize(&mut samples.interpreter, workload.instructions);
    let cold = summarize(&mut samples.cold, workload.instructions);
    let warm = summarize(&mut samples.warm, workload.instructions);
    println!("{}", report_line("Interpreter", &interpreter));
    println!("{}", report_line("Cold DBT", &cold));
    println!("{}", report_line("Warm DBT", &warm));
    let (metrics, cold_counts, warm_counts) = samples.last_metrics.unwrap();
    if workload.name == "frame-loop" {
        println!(
            "Synthetic CPU frame-loop average per frame (median sample, including setup): interpreter {:.1} ns, cold DBT {:.1} ns, warm DBT {:.1} ns",
            median_ns_per_frame(&interpreter),
            median_ns_per_frame(&cold),
            median_ns_per_frame(&warm)
        );
        println!(
            "Last checked sample dispatches per frame: cold {:.2}, warm {:.2}",
            cold_counts.dbt_dispatches as f64 / FRAME_ITERATIONS as f64,
            warm_counts.dbt_dispatches as f64 / FRAME_ITERATIONS as f64,
        );
    }
    cold_counts.report("Last cold sample");
    warm_counts.report("Last warm sample");
    let profile = profiling.then(|| profile_workload(workload, memory, initial_cpu, mode));
    if let Some(profile) = &profile {
        println!(
            "Separate instrumented pass (translation is within selection; native dispatch includes helpers): {profile}"
        );
    }
    let details = RunDetails {
        mode,
        paired: samples.paired,
        cold: cold_counts,
        warm: warm_counts,
        profile,
    };
    println!(
        "Cold DBT compiled {} blocks and emitted {} native bytes in {} dispatches",
        metrics.blocks_compiled, metrics.native_bytes_emitted, metrics.dbt_dispatches
    );
    println!(
        "{}",
        code_size_line(workload.code.len(), metrics.native_bytes_emitted)
    );

    if let Some((info, path)) = export {
        let document = json_document(
            info,
            workload,
            &interpreter,
            &cold,
            &warm,
            &metrics,
            Some(&details),
        );
        std::fs::write(path, document + "\n").expect("write XENORA_DBT_BENCH_JSON");
        println!("JSON results written to {}", path.to_string_lossy());
    }
}

fn main() {
    if let Ok(spec) = std::env::var("XENORA_DBT_BENCH_COMPARE") {
        match compare_files(&spec) {
            Ok(lines) => lines.iter().for_each(|line| println!("{line}")),
            Err(reason) => {
                eprintln!("dbt_bench: cannot compare: {reason}");
                std::process::exit(1);
            }
        }
        return;
    }

    let sample_count = std::env::var("XENORA_DBT_BENCH_SAMPLES")
        .map_or(101, |value| value.parse::<usize>().expect("sample count"));
    assert!(sample_count > 0);
    let warmup_count = std::env::var("XENORA_DBT_BENCH_WARMUP")
        .map_or(10, |value| value.parse::<usize>().expect("warmup count"));

    let workload = match workload(std::env::var("XENORA_DBT_BENCH_WORKLOAD").as_deref().ok()) {
        Ok(workload) => workload,
        Err(reason) => {
            eprintln!("dbt_bench: {reason}");
            std::process::exit(2);
        }
    };

    let selection = match std::env::var("XENORA_DBT_BENCH_LINKING").as_deref() {
        Ok("off") => LinkSelection::Single(LinkMode::Off),
        Ok("on") | Err(std::env::VarError::NotPresent) => LinkSelection::Single(LinkMode::Indirect),
        Ok("native") => LinkSelection::Single(LinkMode::Native),
        Ok("paired") => LinkSelection::OffOn,
        Ok("native-paired") => LinkSelection::IndirectNative,
        Ok("predicted") => LinkSelection::Single(LinkMode::Predicted),
        Ok("predicted-paired") => LinkSelection::IndirectPredicted,
        Ok("hash") => LinkSelection::Single(LinkMode::Hash),
        Ok("hash-paired") => LinkSelection::PredictedHash,
        _ => panic!(
            "XENORA_DBT_BENCH_LINKING must be on, off, paired, native, native-paired, predicted, predicted-paired, hash or hash-paired"
        ),
    };
    let profiling = match std::env::var("XENORA_DBT_BENCH_PROFILE").as_deref() {
        Ok("1") => true,
        Ok("0") | Err(std::env::VarError::NotPresent) => false,
        _ => panic!("XENORA_DBT_BENCH_PROFILE must be 0 or 1"),
    };

    let pe_bytes = build_pe(&workload.code);
    let parsed = ParsedPe::parse(&pe_bytes).unwrap();
    let mut loaded = parsed.load_into_memory(&pe_bytes).unwrap();
    loaded
        .memory
        .map_region(0x2000_0000, 0x10000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let initial_cpu = CpuState::new(loaded.entry_point, STACK_TOP);
    let mut samples = bench_dispatch_chaining(
        &workload,
        &mut loaded.memory,
        &initial_cpu,
        selection,
        warmup_count,
        sample_count,
    );

    println!(
        "{} workload: {} guest instructions per sample, final RAX={}",
        workload.name, workload.instructions, workload.final_rax
    );
    println!("{warmup_count} warmup rounds excluded (XENORA_DBT_BENCH_WARMUP, default 10)");
    println!(
        "Cold DBT includes translation with a fresh engine; warm DBT reuses that engine's cache."
    );
    println!(
        "Percentiles describe this synthetic workload on this host; tail estimates vary with sample count."
    );
    println!("Even sample counts use the midpoint of the two middle values for the median.");
    match selection {
        LinkSelection::OffOn => {
            println!("Paired block linking comparison (alternating off/on order each round)")
        }
        LinkSelection::IndirectNative => println!(
            "Paired branch publication comparison (alternating indirect/native order each round)"
        ),
        LinkSelection::IndirectPredicted => println!(
            "Paired return and indirect prediction (alternating ordinary/predicted order each round)"
        ),
        LinkSelection::PredictedHash => {
            println!("Paired RIP hash comparison (alternating predicted/hash order each round)")
        }
        LinkSelection::Single(_) => {}
    }
    let path = std::env::var_os("XENORA_DBT_BENCH_JSON");
    let info = path
        .as_ref()
        .map(|_| run_info(workload.code.len(), warmup_count));
    for &mode in linking_order(selection, 0) {
        let output = path
            .as_ref()
            .map(|path| export_path(path, selection.paired(), mode));
        report_samples(
            &mut samples[mode as usize],
            &workload,
            &mut loaded.memory,
            &initial_cpu,
            mode,
            profiling,
            info.as_ref().zip(output.as_deref()),
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn paired_order_alternates_without_changing_single_modes() {
        use super::{
            LinkMode::{Hash, Indirect, Native, Off, Predicted},
            LinkSelection::{IndirectNative, IndirectPredicted, OffOn, PredictedHash, Single},
            linking_order,
        };

        assert_eq!(linking_order(OffOn, 0), &[Off, Indirect]);
        assert_eq!(linking_order(OffOn, 1), &[Indirect, Off]);
        assert_eq!(linking_order(OffOn, 2), &[Off, Indirect]);
        assert_eq!(linking_order(IndirectNative, 0), &[Indirect, Native]);
        assert_eq!(linking_order(IndirectNative, 1), &[Native, Indirect]);
        assert_eq!(linking_order(IndirectNative, 2), &[Indirect, Native]);
        assert_eq!(linking_order(Single(Off), 1), &[Off]);
        assert_eq!(linking_order(Single(Indirect), 1), &[Indirect]);
        assert_eq!(linking_order(Single(Native), 1), &[Native]);
        assert_eq!(linking_order(Single(Predicted), 1), &[Predicted]);
        assert_eq!(linking_order(IndirectPredicted, 0), &[Indirect, Predicted]);
        assert_eq!(linking_order(IndirectPredicted, 1), &[Predicted, Indirect]);
        assert_eq!(linking_order(Single(Hash), 1), &[Hash]);
        assert_eq!(linking_order(PredictedHash, 0), &[Predicted, Hash]);
        assert_eq!(linking_order(PredictedHash, 1), &[Hash, Predicted]);
    }

    #[test]
    fn paired_exports_append_mode_to_supplied_path() {
        use super::{
            LinkMode::{Hash, Indirect, Native, Off, Predicted},
            export_path,
        };
        use std::ffi::OsStr;

        let path = OsStr::new("results/run.json");
        assert_eq!(export_path(path, false, Indirect), path);
        assert_eq!(export_path(path, false, Native), path);
        assert_eq!(export_path(path, false, Predicted), path);
        assert_eq!(export_path(path, true, Hash), "results/run.json.hash.json");
        assert_eq!(
            export_path(path, true, Predicted),
            "results/run.json.predicted.json"
        );
        assert_eq!(export_path(path, true, Off), "results/run.json.off.json");
        assert_eq!(
            export_path(path, true, Indirect),
            "results/run.json.on.json"
        );
        assert_eq!(
            export_path(path, true, Native),
            "results/run.json.native.json"
        );
    }

    #[test]
    fn code_size_report_compares_fixture_and_emitted_bytes() {
        use super::code_size_line;

        assert_eq!(
            code_size_line(20, 50),
            "Last measured cold DBT code size: 20 guest fixture bytes, 50 emitted native bytes (2.50x); includes block overhead and any retranslations"
        );
        assert_eq!(
            code_size_line(0, 50),
            "Last measured cold DBT code size: 50 emitted native bytes; empty guest fixture (ratio unavailable)"
        );
    }

    #[test]
    fn single_sample_has_no_spread() {
        use super::{Duration, percentile};

        let samples = [Duration::from_micros(50)];
        for fraction in [0.25, 0.50, 0.75, 0.95, 0.99] {
            assert_eq!(percentile(&samples, fraction), samples[0]);
        }
    }

    #[test]
    fn percentiles_interpolate_across_even_samples() {
        use super::{Duration, percentile};

        let samples = [10, 20, 30, 100].map(Duration::from_micros);
        assert_eq!(percentile(&samples, 0.50), Duration::from_micros(25));
        assert_eq!(percentile(&samples, 0.95), Duration::from_nanos(89_500));
        assert_eq!(percentile(&samples, 0.99), Duration::from_nanos(97_900));
        assert_eq!(
            percentile(&samples, 0.75) - percentile(&samples, 0.25),
            Duration::from_nanos(30_000)
        );
    }

    #[test]
    fn median_uses_the_middle_of_odd_samples() {
        use super::{Duration, percentile};

        let samples = [10, 20, 100].map(Duration::from_micros);
        assert_eq!(percentile(&samples, 0.50), Duration::from_micros(20));
    }

    #[test]
    fn json_strings_escape_quotes_backslashes_and_controls() {
        use super::json_string;

        assert_eq!(json_string("plain"), r#""plain""#);
        assert_eq!(json_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(json_string("l1\nl2\r\t"), r#""l1\nl2\r\t""#);
        assert_eq!(json_string("\u{1}\u{1f}"), r#""\u0001\u001f""#);
        // Non-ASCII text needs no escape in UTF-8 JSON.
        assert_eq!(json_string("Zażółć"), "\"Zażółć\"");
    }

    #[test]
    fn unknown_values_and_non_finite_rates_are_null() {
        use super::{json_f64, json_option};

        assert_eq!(json_option(None::<u64>, |v| v.to_string()), "null");
        assert_eq!(json_option(Some(7_u64), |v| v.to_string()), "7");
        assert_eq!(json_f64(f64::INFINITY), "null");
        assert_eq!(json_f64(f64::NAN), "null");
        assert_eq!(json_f64(12.5), "12.5");
    }

    #[test]
    fn document_has_every_field_with_the_summary_values() {
        fn fixed_summary(median_us: u64) -> super::Summary {
            use super::Duration;
            super::Summary {
                samples: 3,
                median: Duration::from_micros(median_us),
                min: Duration::from_micros(10),
                max: Duration::from_micros(100),
                p95: Duration::from_nanos(92_000),
                p99: Duration::from_nanos(98_400),
                iqr: Duration::from_micros(45),
                mips: 500.25,
            }
        }

        fn fixed_info() -> super::RunInfo {
            super::RunInfo {
                unix_time: Some(1_700_000_000),
                cpu: Some("Test \"CPU\"\\1".to_owned()),
                os: "macos",
                os_version: None,
                arch: "aarch64",
                revision: Some("0123abcd".to_owned()),
                dirty: Some(false),
                debug_assertions: false,
                build_label: Some("fat-lto".to_owned()),
                guest_code_bytes: 40_011,
                warmup: 10,
            }
        }

        use super::{DbtMetrics, add_chain, json_document};

        let metrics = DbtMetrics {
            blocks_compiled: 626,
            blocks_invalidated: 0,
            cache_hits: 0,
            cache_misses: 626,
            native_bytes_emitted: 245_168,
            dbt_dispatches: 626,
            instructions_executed: 10_002,
            interpreter_fallbacks: 1,
            service_calls: 0,
        };
        let workload = add_chain();
        let document = json_document(
            &fixed_info(),
            &workload,
            &fixed_summary(20),
            &fixed_summary(30),
            &fixed_summary(40),
            &metrics,
            None,
        );
        let summary = |median: &str| {
            format!(
                r#"{{"samples":3,"median_ns":{median},"min_ns":10000,"max_ns":100000,"p95_ns":92000,"p99_ns":98400,"iqr_ns":45000,"median_mips":500.25}}"#
            )
        };
        let expected = format!(
            concat!(
                r#"{{"format_version":1,"benchmark":"dbt_bench","unix_time":1700000000,"#,
                r#""host":{{"cpu":"Test \"CPU\"\\1","os":"macos","os_version":null,"arch":"aarch64"}},"#,
                r#""source":{{"revision":"0123abcd","dirty":false}},"#,
                r#""build":{{"debug_assertions":false,"label":"fat-lto"}},"#,
                r#""workload":{{"name":"add-chain","guest_instructions":{},"guest_code_bytes":40011,"instruction_budget":20000,"warmup_rounds":10}},"#,
                r#""timings":{{"interpreter":{},"cold_dbt":{},"warm_dbt":{}}},"#,
                r#""cold_dbt_metrics":{{"blocks_compiled":626,"cache_hits":0,"cache_misses":626,"native_bytes_emitted":245168,"dbt_dispatches":626,"instructions_executed":10002,"interpreter_fallbacks":1,"service_calls":0}}}}"#,
            ),
            workload.instructions,
            summary("20000"),
            summary("30000"),
            summary("40000"),
        );
        assert_eq!(document, expected);
    }

    #[test]
    fn text_report_keeps_its_format() {
        fn fixed_summary(median_us: u64) -> super::Summary {
            use super::Duration;
            super::Summary {
                samples: 3,
                median: Duration::from_micros(median_us),
                min: Duration::from_micros(10),
                max: Duration::from_micros(100),
                p95: Duration::from_nanos(92_000),
                p99: Duration::from_nanos(98_400),
                iqr: Duration::from_micros(45),
                mips: 500.25,
            }
        }

        use super::report_line;

        assert_eq!(
            report_line("Cold DBT", &fixed_summary(20)),
            "Cold DBT: 3 samples, median 20µs, min 10µs, max 100µs, p95 92µs, p99 98.4µs, IQR 45µs, median 500.25 MIPS"
        );
    }

    #[test]
    fn summary_matches_the_percentile_helper() {
        use super::{Duration, summarize};

        let mut samples = [100, 10, 30, 20].map(Duration::from_micros);
        let s = summarize(&mut samples, 10_002);
        assert_eq!(s.samples, 4);
        assert_eq!(s.median, Duration::from_micros(25));
        assert_eq!(s.min, Duration::from_micros(10));
        assert_eq!(s.max, Duration::from_micros(100));
        assert_eq!(s.p95, Duration::from_nanos(89_500));
        assert_eq!(s.p99, Duration::from_nanos(97_900));
        assert_eq!(s.iqr, Duration::from_micros(30));
        assert_eq!(s.mips, 10_002_f64 / 25e-6 / 1e6);
    }

    // `cargo bench` builds this target with `--cfg test` but without `--test`,
    // so this module is compiled with its #[test] functions removed and shared
    // helpers look unused there.
    #[allow(dead_code)]
    fn comparable_document() -> super::Json {
        super::parse_json(concat!(
            r#"{"format_version":1,"benchmark":"dbt_bench","unix_time":1,"#,
            r#""host":{"cpu":"Apple M5","os":"macos","os_version":"27.2.1","arch":"aarch64"},"#,
            r#""source":{"revision":"aaaa","dirty":false},"#,
            r#""build":{"debug_assertions":false,"label":null},"#,
            r#""workload":{"name":"add_rax_chain","guest_instructions":10002,"guest_code_bytes":40011,"instruction_budget":20000,"warmup_rounds":10},"#,
            r#""timings":{"#,
            r#""interpreter":{"samples":101,"median_ns":900000,"min_ns":1,"max_ns":2,"p95_ns":1,"p99_ns":1,"iqr_ns":20000,"median_mips":11.1},"#,
            r#""cold_dbt":{"samples":101,"median_ns":1100000,"min_ns":1,"max_ns":2,"p95_ns":1,"p99_ns":1,"iqr_ns":40000,"median_mips":9.1},"#,
            r#""warm_dbt":{"samples":101,"median_ns":22000,"min_ns":1,"max_ns":2,"p95_ns":1,"p99_ns":1,"iqr_ns":500,"median_mips":454.6}},"#,
            r#""cold_dbt_metrics":{"blocks_compiled":626,"cache_hits":0,"cache_misses":626,"native_bytes_emitted":245168,"dbt_dispatches":626,"instructions_executed":10002,"interpreter_fallbacks":0,"service_calls":0}}"#,
        ))
        .expect("fixture parses")
    }

    /// Replaces the value at a dotted path, which must exist except for its last key.
    #[allow(dead_code)]
    fn set(doc: &mut super::Json, path: &str, value: super::Json) {
        let (parent, key) = path.rsplit_once('.').map_or(("", path), |(p, k)| (p, k));
        let mut node = doc;
        for step in parent.split('.').filter(|s| !s.is_empty()) {
            let super::Json::Object(fields) = node else {
                panic!("{step} is not in an object")
            };
            node = &mut fields.iter_mut().find(|(k, _)| k == step).expect(step).1;
        }
        let super::Json::Object(fields) = node else {
            panic!("{path} has no parent object")
        };
        match fields.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value,
            None => fields.push((key.to_owned(), value)),
        }
    }

    #[test]
    fn reader_accepts_json_values() {
        use super::{Json, parse_json};

        let doc = parse_json(
            r#" { "a" : [1, -0.5, 2e3, 3E-2, true, false, null, {}, []], "s": "q\"b\\s\/n\n\té😀 Zażółć" } "#,
        )
        .unwrap();
        assert_eq!(
            doc.get("a"),
            Some(&Json::Array(vec![
                Json::Number("1".to_owned()),
                Json::Number("-0.5".to_owned()),
                Json::Number("2e3".to_owned()),
                Json::Number("3E-2".to_owned()),
                Json::Bool(true),
                Json::Bool(false),
                Json::Null,
                Json::Object(vec![]),
                Json::Array(vec![]),
            ]))
        );
        assert_eq!(
            doc.get("s"),
            Some(&Json::String("q\"b\\s/n\n\té😀 Zażółć".to_owned()))
        );
        assert_eq!(doc.get("a.b"), None);
        assert_eq!(doc.get("missing"), None);
    }

    #[test]
    fn reader_rejects_malformed_json() {
        use super::parse_json;

        let deep = "[".repeat(40) + &"]".repeat(40);
        for bad in [
            "",
            "{",
            r#"{"a":1,}"#,
            r#"{"a" 1}"#,
            r#"{"a":1,"a":2}"#,
            "[1 2]",
            "01",
            "1.",
            "-",
            "1e",
            "+1",
            "tru",
            r#""open"#,
            "\"tab\tinside\"",
            r#""\x""#,
            r#""\u12g4""#,
            r#""\u+123""#,
            r#""\ud83d""#,
            r#""\ude00""#,
            r#""\ud83dA""#,
            "{} {}",
            deep.as_str(),
        ] {
            assert!(parse_json(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn exported_document_reads_back() {
        use super::{DbtMetrics, Duration, Json, RunInfo, Summary, json_document, parse_json};

        let summary = Summary {
            samples: 7,
            median: Duration::from_nanos(1_234_567),
            min: Duration::from_nanos(1),
            max: Duration::from_nanos(9),
            p95: Duration::from_nanos(8),
            p99: Duration::from_nanos(9),
            iqr: Duration::from_nanos(3),
            mips: 8.25,
        };
        let info = RunInfo {
            unix_time: None,
            cpu: Some("CPU \"x\" \\ \u{1}".to_owned()),
            os: "macos",
            os_version: None,
            arch: "aarch64",
            revision: None,
            dirty: Some(true),
            debug_assertions: true,
            build_label: Some("é label".to_owned()),
            guest_code_bytes: 5,
            warmup: 2,
        };
        let metrics = DbtMetrics {
            native_bytes_emitted: 42,
            ..DbtMetrics::default()
        };
        let workload = super::branch_loop();
        let doc = parse_json(&json_document(
            &info, &workload, &summary, &summary, &summary, &metrics, None,
        ))
        .unwrap();
        let string = |s: &str| Some(Json::String(s.to_owned()));
        assert_eq!(doc.get("host.cpu").cloned(), string("CPU \"x\" \\ \u{1}"));
        assert_eq!(doc.get("build.label").cloned(), string("é label"));
        assert_eq!(doc.get("host.os_version"), Some(&Json::Null));
        assert_eq!(doc.get("source.dirty"), Some(&Json::Bool(true)));
        assert_eq!(
            doc.get("timings.cold_dbt.median_ns"),
            Some(&Json::Number("1234567".to_owned()))
        );
        assert_eq!(
            doc.get("cold_dbt_metrics.native_bytes_emitted"),
            Some(&Json::Number("42".to_owned()))
        );
    }

    #[test]
    fn comparison_reports_changes_against_the_spread() {
        use super::{Json, compare_documents};

        let baseline = comparable_document();
        let mut candidate = comparable_document();
        set(
            &mut candidate,
            "source.revision",
            Json::String("bbbb".to_owned()),
        );
        set(&mut candidate, "source.dirty", Json::Bool(true));
        // 900 µs -> 846 µs is 54 µs, beyond the larger IQR of 20 µs.
        set(
            &mut candidate,
            "timings.interpreter.median_ns",
            Json::Number("846000".to_owned()),
        );
        // 1.1 ms -> 1.12 ms is 20 µs, within the larger IQR of 45 µs.
        set(
            &mut candidate,
            "timings.cold_dbt.median_ns",
            Json::Number("1120000".to_owned()),
        );
        set(
            &mut candidate,
            "timings.cold_dbt.iqr_ns",
            Json::Number("45000".to_owned()),
        );
        set(
            &mut candidate,
            "cold_dbt_metrics.native_bytes_emitted",
            Json::Number("290184".to_owned()),
        );
        set(
            &mut candidate,
            "host.os_version",
            Json::String("27.3".to_owned()),
        );

        let lines = compare_documents(&baseline, &candidate).unwrap();
        assert_eq!(
            lines,
            [
                "Baseline:  aaaa",
                "Candidate: bbbb with local changes",
                "Host: Apple M5, macos aarch64; debug assertions false; build label none",
                "Note: OS version differs: baseline 27.2.1, candidate 27.3",
                "Interpreter: median 900µs -> 846µs (-6.00%), larger than the larger IQR 20µs",
                "Cold DBT: median 1.1ms -> 1.12ms (+1.82%), within the larger IQR 45µs",
                "Warm DBT: median 22µs -> 22µs (+0.00%), within the larger IQR 500ns",
                "Cold DBT native_bytes_emitted: 245168 -> 290184 (+18.36%)",
            ]
        );

        let same = compare_documents(&baseline, &baseline).unwrap();
        assert_eq!(same.last().unwrap(), "Cold DBT core counters are identical");
    }

    #[test]
    fn comparison_rejects_every_mismatching_field() {
        use super::{Json, compare_documents};

        // Written out independently of MATCHING_FIELDS, so dropping a field
        // there fails this test.
        for path in [
            "format_version",
            "benchmark",
            "host.cpu",
            "host.os",
            "host.arch",
            "build.debug_assertions",
            "build.label",
            "workload.name",
            "workload.guest_instructions",
            "workload.guest_code_bytes",
            "workload.instruction_budget",
            "workload.warmup_rounds",
            "timings.interpreter.samples",
            "timings.cold_dbt.samples",
            "timings.warm_dbt.samples",
        ] {
            let mut candidate = comparable_document();
            let other = match path {
                "build.debug_assertions" => Json::Bool(true),
                "build.label" => Json::String("fat-lto".to_owned()),
                // A valid but different version is refused as unsupported first.
                "format_version" => Json::Number("2".to_owned()),
                p if p.contains("samples")
                    || p.starts_with("workload.") && p != "workload.name" =>
                {
                    Json::Number("7".to_owned())
                }
                _ => Json::String("other".to_owned()),
            };
            set(&mut candidate, path, other);
            let error = compare_documents(&comparable_document(), &candidate).expect_err(path);
            assert!(
                error.contains(path) || path == "format_version" && error.contains("version"),
                "{path}: {error}"
            );
        }
    }

    #[test]
    fn comparison_needs_known_hosts_and_matching_labels() {
        use super::{Json, compare_documents};

        for path in ["host.cpu", "host.os", "host.arch"] {
            let mut unknown = comparable_document();
            set(&mut unknown, path, Json::Null);
            let error = compare_documents(&unknown, &unknown).expect_err(path);
            assert!(error.contains("unknown in the baseline"), "{error}");
        }

        // A document written before the label existed counts as having no label.
        let mut old = comparable_document();
        let Json::Object(fields) = &mut old else {
            unreachable!()
        };
        let build = &mut fields.iter_mut().find(|(k, _)| k == "build").unwrap().1;
        let Json::Object(build) = build else {
            unreachable!()
        };
        build.retain(|(k, _)| k != "label");
        assert!(compare_documents(&old, &comparable_document()).is_ok());

        let mut labelled = comparable_document();
        set(
            &mut labelled,
            "build.label",
            Json::String("fat-lto".to_owned()),
        );
        assert!(compare_documents(&old, &labelled).is_err());
        assert!(compare_documents(&labelled, &labelled).is_ok());

        let mut missing = comparable_document();
        let Json::Object(fields) = &mut missing else {
            unreachable!()
        };
        fields.retain(|(k, _)| k != "workload");
        let error = compare_documents(&comparable_document(), &missing).unwrap_err();
        assert!(error.contains("missing field `workload.name`"), "{error}");
    }

    #[test]
    fn workload_layouts_match_their_independent_instruction_counts() {
        use super::{
            ADDS, BRANCH_ITERATIONS, MEMORY_ITERATIONS, add_chain, branch_loop, checked_memory,
        };

        let add = add_chain();
        assert_eq!(add.name, "add-chain");
        assert_eq!(add.code.len(), 10 + ADDS * 4 + 1);
        assert_eq!(add.instructions, ADDS + 2);
        assert_eq!(add.final_rax, ADDS as u64);
        assert_eq!(add.code[..2], [0x48, 0xB8]);
        assert_eq!(add.code.last(), Some(&0xF4));

        let branch = branch_loop();
        assert_eq!(branch.name, "branch-loop");
        assert_eq!(branch.code.len(), 10 + 4 + 2 + 1);
        assert_eq!(branch.instructions, 1 + BRANCH_ITERATIONS * 2 + 1);
        assert_eq!(branch.final_rax, 0);
        assert_eq!(branch.code[10..14], [0x48, 0x83, 0xE8, 0x01]);
        // The jump ends at byte 16 and byte 10 is six bytes earlier.
        assert_eq!(branch.code[14..16], [0x75, 0xFA]);

        let memory = checked_memory();
        assert_eq!(memory.name, "checked-memory");
        assert_eq!(memory.code.len(), 10 + 10 + MEMORY_ITERATIONS * 11 + 1);
        assert_eq!(memory.instructions, 2 + MEMORY_ITERATIONS * 4 + 1);
        assert_eq!(memory.final_rax, MEMORY_ITERATIONS as u64);
        assert_eq!(memory.code[10..12], [0x48, 0xB9]);
        assert!(MEMORY_ITERATIONS * 4 <= 0x4000);
    }

    #[test]
    fn call_return_loop_has_balanced_calls_and_exact_budget() {
        let workload = super::call_return_loop();
        // CALL's next address is byte 12; its helper starts at byte 18.
        assert_eq!(&workload.code[7..12], &[0xE8, 6, 0, 0, 0]);
        // JNZ's next address is byte 17; the loop starts at byte 7.
        assert_eq!(&workload.code[15..18], &[0x75, 0xF6, 0xF4]);
        assert_eq!(&workload.code[18..], &[0x48, 0x83, 0xC0, 1, 0xC3]);
        assert_eq!(workload.instructions, 15_003);
        assert_eq!(workload.final_rax, 3_000);
    }

    #[test]
    fn frame_loop_comparison_requires_matching_positive_frame_counts() {
        use super::{Json, compare_documents, parse_json};
        let mut before = comparable_document();
        set(
            &mut before,
            "workload.name",
            Json::String("frame-loop".to_owned()),
        );
        set(
            &mut before,
            "frame_loop",
            parse_json(r#"{"frames":60,"updates_per_frame":32}"#).unwrap(),
        );
        let mut after = before.clone();
        let report = compare_documents(&before, &after).unwrap();
        assert!(report.iter().any(|line| line == "Interpreter: average per synthetic frame 15000.0 -> 15000.0 ns (median sample including setup)"));
        set(
            &mut after,
            "frame_loop.frames",
            Json::Number("0".to_owned()),
        );
        assert!(
            compare_documents(&before, &after)
                .unwrap_err()
                .contains("frame_loop.frames")
        );
        set(
            &mut after,
            "frame_loop.frames",
            Json::Number("60".to_owned()),
        );
        set(
            &mut after,
            "frame_loop.updates_per_frame",
            Json::Number("31".to_owned()),
        );
        assert!(
            compare_documents(&before, &after)
                .unwrap_err()
                .contains("frame_loop.updates_per_frame")
        );
    }

    #[test]
    fn compare_loop_has_two_flag_overwriting_successors_and_exact_count() {
        let workload = super::compare_loop();
        assert_eq!(workload.instructions, 19_504);
        assert_eq!(workload.final_rax, 4_500);
        assert_eq!(
            &workload.code[..9],
            &[0xb9, 0xb8, 0x0b, 0, 0, 0x31, 0xc0, 0x31, 0xd2]
        );
        assert_eq!(&workload.code[9..14], &[0x83, 0xfa, 0, 0x74, 8]);
        assert_eq!(
            &workload.code[14..22],
            &[0x83, 0xc2, 0xff, 0x83, 0xc0, 2, 0xeb, 6]
        );
        assert_eq!(&workload.code[22..28], &[0x83, 0xc2, 1, 0x83, 0xc0, 1]);
        assert_eq!(&workload.code[28..], &[0x83, 0xe9, 1, 0x75, 0xe8, 0xf4]);
    }

    #[test]
    fn register_cache_workloads_have_exact_layout_and_accumulator_results() {
        use super::{gpr_cache_loop, register_cache_totals, xmm_cache_loop};
        assert_eq!(
            register_cache_totals(),
            [2_000, 2_001_000, 1_335_334_000, 668_668_500_500]
        );
        let gpr = gpr_cache_loop();
        assert_eq!(gpr.instructions, 11_006);
        assert_eq!(gpr.final_rax, 2_000);
        assert_eq!(
            &gpr.code[14..40],
            [
                0x48, 0x83, 0xc0, 1, 0x48, 0x01, 0xc3, 0x48, 0x01, 0xda, 0x49, 0x01, 0xd0
            ]
            .repeat(2)
        );
        assert_eq!(
            &gpr.code[40..],
            &[0x83, 0xe9, 1, 0x83, 0xf9, 0, 0x75, 0xde, 0xf4]
        );
        let xmm = xmm_cache_loop();
        assert_eq!(xmm.instructions, 10_010);
        assert_eq!(xmm.final_rax, 0xafbf_9a14);
        assert_eq!(
            xmm.final_xmm,
            [
                (0, 0x0000_07d0_0000_07d0_0000_07d0_0000_07d0),
                (1, 0x001e_8868_001e_8868_001e_8868_001e_8868),
                (2, 0x4f97_9470_4f97_9470_4f97_9470_4f97_9470),
                (3, 0xafbf_9a14_afbf_9a14_afbf_9a14_afbf_9a14),
                (4, 0x0000_0001_0000_0001_0000_0001_0000_0001),
            ]
        );
        assert_eq!(
            &xmm.code[35..67],
            [
                0x66, 0x0f, 0xfe, 0xc4, 0x66, 0x0f, 0xfe, 0xc8, 0x66, 0x0f, 0xfe, 0xd1, 0x66, 0x0f,
                0xfe, 0xda
            ]
            .repeat(2)
        );
        assert_eq!(
            &xmm.code[67..],
            &[0x83, 0xe9, 1, 0x75, 0xdb, 0x66, 0x0f, 0x7e, 0xd8, 0xf4]
        );
    }

    #[test]
    fn frame_loop_has_exact_guest_outputs_and_balanced_updates() {
        let workload = super::frame_loop();
        assert_eq!(workload.instructions, 17_469);
        assert_eq!(workload.final_rax, 7_680);
        assert_eq!(
            workload.final_xmm,
            [
                (0, 0x44F0_0000_44F0_0000_44F0_0000_44F0_0000),
                (1, 0x3F80_0000_3F80_0000_3F80_0000_3F80_0000),
            ]
        );
        assert_eq!(&workload.code[26..33], &[0x4c, 0x8d, 0x15, 19, 0, 0, 0]);
        assert_eq!(
            &workload.code[33..52],
            &[
                0xba, 32, 0, 0, 0, 0x41, 0xff, 0xd2, 0x83, 0xea, 1, 0x75, 0xf8, 0x83, 0xe9, 1,
                0x75, 0xee, 0xf4,
            ]
        );
        assert_eq!(
            &workload.code[52..],
            &[
                0x48, 0x83, 0xc0, 1, 0x48, 0x83, 0xc3, 2, 0x48, 0x83, 0xc0, 3, 0x48, 0x83, 0xc3, 4,
                0x0f, 0x58, 0xc1, 0xc3,
            ]
        );
        let mut samples = [std::time::Duration::from_micros(60)];
        let summary = super::summarize(&mut samples, workload.instructions);
        assert_eq!(super::median_ns_per_frame(&summary), 1_000.0);
    }

    #[test]
    fn compute_and_indirect_workloads_check_exact_guest_results() {
        use super::{
            CALL_ITERATIONS, COMPUTE_ITERATIONS, crypto_loop, fp_loop, indirect_call_loop,
        };
        let fp = fp_loop();
        assert_eq!(fp.instructions, 4_007);
        assert_eq!(fp.final_rax, 0x447a_4000);
        assert_eq!(
            fp.final_xmm,
            [(0, 0x447a_4000_447a_4000_447a_4000_447a_4000)]
        );
        assert_eq!(
            &fp.code[21..32],
            &[
                0x0f, 0x58, 0xc1, 0x0f, 0x59, 0xc1, 0x83, 0xe9, 1, 0x75, 0xf5
            ]
        );
        assert_eq!(fp.instructions, 7 + COMPUTE_ITERATIONS * 4);

        let crypto = crypto_loop();
        assert_eq!(crypto.instructions, 7_009);
        assert_eq!(crypto.final_rax, 15);
        assert_eq!(
            crypto.final_xmm,
            [(0, 0), (2, u128::from_le_bytes([0x63; 16])), (5, 15)]
        );
        assert_eq!(crypto.instructions, 9 + COMPUTE_ITERATIONS * 7);

        let indirect = indirect_call_loop();
        assert_eq!(indirect.instructions, 15_004);
        assert_eq!(indirect.final_rax, CALL_ITERATIONS as u64);
        // LEA ends at byte 14, with the helper at byte 23. JNZ ends
        // at byte 22 and returns to the CALL at byte 14.
        assert_eq!(&indirect.code[7..14], &[0x4c, 0x8d, 0x15, 9, 0, 0, 0]);
        assert_eq!(
            &indirect.code[14..23],
            &[0x41, 0xff, 0xd2, 0x83, 0xe9, 1, 0x75, 0xf8, 0xf4]
        );
        assert_eq!(&indirect.code[23..], &[0x48, 0x83, 0xc0, 1, 0xc3]);
    }

    #[test]
    fn polymorphic_workload_has_distinct_checked_targets() {
        let workload = super::polymorphic_loop();
        assert_eq!(workload.instructions, 8_005);
        assert_eq!(workload.final_rax, 1_500);
        assert_eq!(
            &workload.code[7..21],
            &[0x4c, 0x8d, 0x15, 22, 0, 0, 0, 0x4c, 0x8d, 0x1d, 20, 0, 0, 0]
        );
        assert_eq!(
            &workload.code[36..46],
            &[0x83, 0xc0, 1, 0xeb, 5, 0x83, 0xc0, 2, 0xeb, 0]
        );
        assert_eq!(&workload.code[46..], &[0x83, 0xe9, 1, 0x75, 0xe2, 0xf4]);
    }

    #[test]
    fn dispatch_samples_measure_per_run_lookups_and_native_links() {
        use super::{DbtMetrics, DispatchSample, LinkMetrics, RipHashMetrics};
        let before = (
            DbtMetrics {
                cache_hits: 10,
                cache_misses: 3,
                ..Default::default()
            },
            LinkMetrics {
                links_followed: 14,
                flag_spills_elided: 4,
                ..Default::default()
            },
            2,
            RipHashMetrics::default(),
        );
        let after = (
            DbtMetrics {
                cache_hits: 16,
                cache_misses: 5,
                ..Default::default()
            },
            LinkMetrics {
                links_followed: 20,
                flag_spills_elided: 7,
                ..Default::default()
            },
            5,
            RipHashMetrics {
                probes: 4,
                followed: 3,
                insertions: 2,
                evictions: 1,
            },
        );
        let sample = DispatchSample::between(before, after);
        assert_eq!(sample.cache_hits, 6);
        assert_eq!(sample.cache_misses, 2);
        assert_eq!(sample.cache_hit_rate(), Some(0.75));
        assert_eq!(sample.links_followed, 6);
        assert_eq!(sample.flag_spills_elided, 3);
        assert_eq!(sample.native_branch_publications, 3);
        assert_eq!(sample.rip_hash.followed, 3);
        assert_eq!(DispatchSample::default().cache_hit_rate(), None);
    }

    #[test]
    fn linking_comparison_labels_explicit_and_legacy_modes() {
        use super::{DispatchSample, Json, LinkMode, RunDetails, compare_documents, parse_json};
        let legacy = comparable_document();
        let with_mode = |mode| {
            let details = RunDetails {
                mode,
                paired: true,
                cold: DispatchSample {
                    native_branch_publications: if mode == LinkMode::Native { 3 } else { 0 },
                    ..Default::default()
                },
                warm: DispatchSample {
                    cache_hits: 8,
                    ..Default::default()
                },
                profile: None,
            };
            let mut doc = legacy.clone();
            let Json::Object(fields) = &mut doc else {
                unreachable!()
            };
            fields.push((
                "dispatch_details".to_owned(),
                parse_json(&details.json()).unwrap(),
            ));
            doc
        };
        let on = with_mode(LinkMode::Indirect);
        let off = with_mode(LinkMode::Off);
        let native = with_mode(LinkMode::Native);
        let predicted = with_mode(LinkMode::Predicted);
        let hash = with_mode(LinkMode::Hash);
        assert_eq!(
            hash.get("dispatch_details.rip_hash_prediction"),
            Some(&Json::Bool(true))
        );
        assert_eq!(
            hash.get("dispatch_details.return_prediction"),
            Some(&Json::Bool(true))
        );
        assert!(
            compare_documents(&predicted, &hash)
                .unwrap()
                .iter()
                .any(|line| line == "RIP hash prediction: off -> on")
        );
        assert_eq!(
            predicted.get("dispatch_details.return_prediction"),
            Some(&Json::Bool(true))
        );
        assert_eq!(
            predicted.get("dispatch_details.native_branch_publication"),
            Some(&Json::Bool(false))
        );
        assert!(
            compare_documents(&on, &predicted)
                .unwrap()
                .iter()
                .any(|line| line == "Return and indirect prediction: off -> on")
        );
        assert!(
            compare_documents(&legacy, &predicted)
                .unwrap()
                .iter()
                .any(|line| line == "Return and indirect prediction: unknown -> on")
        );
        assert_eq!(
            on.get("dispatch_details.warm.cache_hits"),
            Some(&Json::Number("8".to_owned()))
        );
        assert_eq!(
            on.get("dispatch_details.warm.cache_hit_rate"),
            Some(&Json::Number("1".to_owned()))
        );
        assert_eq!(
            on.get("dispatch_details.paired_sampling"),
            Some(&Json::Bool(true))
        );
        assert_eq!(on.get("dispatch_details.profile"), Some(&Json::Null));
        assert_eq!(
            native.get("dispatch_details.block_linking"),
            Some(&Json::Bool(true))
        );
        assert_eq!(
            native.get("dispatch_details.native_branch_publication"),
            Some(&Json::Bool(true))
        );
        assert_eq!(
            native.get("dispatch_details.cold.native_branch_publications"),
            Some(&Json::Number("3".to_owned()))
        );
        let comparison = compare_documents(&on, &native).unwrap();
        assert!(
            comparison
                .iter()
                .any(|line| line == "Native branch publication: off -> on")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Cold DBT native branch publications: 0 -> 3")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Warm DBT native branch publications: 0 -> 0")
        );
        assert!(
            compare_documents(&legacy, &native)
                .unwrap()
                .iter()
                .any(|line| line == "Native branch publication: unknown -> on")
        );
        // The previous version-1 schema already had dispatch details but
        // neither the native-publication flag nor its phase counters.
        let mut previous = on.clone();
        let Json::Object(fields) = &mut previous else {
            unreachable!()
        };
        let (_, Json::Object(details)) = fields
            .iter_mut()
            .find(|(key, _)| key == "dispatch_details")
            .unwrap()
        else {
            unreachable!()
        };
        details.retain(|(key, _)| key != "native_branch_publication");
        for phase in ["cold", "warm"] {
            let (_, Json::Object(counters)) =
                details.iter_mut().find(|(key, _)| key == phase).unwrap()
            else {
                unreachable!()
            };
            counters.retain(|(key, _)| key != "native_branch_publications");
        }
        let comparison = compare_documents(&previous, &native).unwrap();
        assert!(
            comparison
                .iter()
                .any(|line| line == "Native branch publication: unknown -> on")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Cold DBT native branch publications: unknown -> 3")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Warm DBT native branch publications: unknown -> 0")
        );
        let comparison = compare_documents(&off, &on).unwrap();
        assert!(
            comparison
                .iter()
                .any(|line| line == "Sampling: paired-alternating -> paired-alternating")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Block linking: off -> on")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Warm dispatcher cache hits / lookups: 8/8 -> 8/8")
        );
        assert!(
            comparison
                .iter()
                .any(|line| line == "Warm DBT links_followed: 0 -> 0")
        );
        assert!(
            compare_documents(&legacy, &on)
                .unwrap()
                .iter()
                .any(|line| line == "Block linking: unknown -> on")
        );
    }

    #[test]
    fn workload_selection_is_exact_and_reports_unknown_names() {
        use super::workload;

        assert_eq!(workload(None).unwrap().name, "add-chain");
        assert_eq!(workload(Some("branch-loop")).unwrap().name, "branch-loop");
        assert_eq!(
            workload(Some("call-return-loop")).unwrap().name,
            "call-return-loop"
        );
        assert_eq!(
            workload(Some("checked-memory")).unwrap().name,
            "checked-memory"
        );
        for name in [
            "fp-loop",
            "crypto-loop",
            "indirect-call-loop",
            "polymorphic-loop",
        ] {
            assert_eq!(workload(Some(name)).unwrap().name, name);
        }
        assert_eq!(workload(Some("frame-loop")).unwrap().name, "frame-loop");
        assert_eq!(workload(Some("compare-loop")).unwrap().name, "compare-loop");
        assert_eq!(
            workload(Some("gpr-cache-loop")).unwrap().name,
            "gpr-cache-loop"
        );
        assert_eq!(
            workload(Some("xmm-cache-loop")).unwrap().name,
            "xmm-cache-loop"
        );
        let error = workload(Some("branches")).unwrap_err();
        assert!(error.contains("unknown workload"), "{error}");
        assert!(error.contains("branch-loop"), "{error}");
    }
}
