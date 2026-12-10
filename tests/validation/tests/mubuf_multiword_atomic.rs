// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent expected values for the MUBUF multi-word and atomic subset:
//! `buffer_load_dwordx2`, `buffer_load_dwordx4`, `buffer_store_dwordx2`,
//! `buffer_store_dwordx4`, `buffer_atomic_add` and
//! `buffer_atomic_cmpswap`, including the returning (GLC) forms.
//!
//! The expectations are derived only from the public AMD "RDNA 2" Instruction
//! Set Architecture Reference Guide — section 7.2 (buffer descriptors and the
//! indexed address), 7.5 (bounds), 12.6 (MUBUF data movement and atomics) and
//! 13.3.2 (encoding) — and from the synthetic binding ABI described in
//! `docs/shaders/buffer-memory.md`: each lane presents dispatch index V0, an
//! indexed access addresses output word `V0 + component`, and a program that
//! uses indexed or atomic buffer memory shares one zero-initialized output
//! image. Nothing here reads the ISA crate, the semantic registry, the
//! production decoder, the reference interpreter or the shader compiler.
//!
//! Readings of the guide (not hardware evidence):
//! - `BUFFER_LOAD_DWORDX2/X4` transfer the addressed word and the next one or
//!   three words; a component with no backing input word reads as zero.
//! - `BUFFER_STORE_DWORDX2/X4` write two or four consecutive words; a write
//!   outside the bounded output image is dropped, exactly like the reference.
//! - `BUFFER_ATOMIC_ADD` stores `old + SRC` reduced modulo 2^32 and
//!   `BUFFER_ATOMIC_CMPSWAP` stores `SRC` only when the old word equals the
//!   compare word (`V_DATA[1]`); otherwise the old word is preserved.
//! - GLC selects the returning form: the destination pair/quad receives the
//!   old word after `s_waitcnt vmcnt(0)`, while the non-returning form is
//!   discharged by the vector-store wait.
//! - A lane whose EXEC bit is clear keeps its VGPRs, but the fixture ABI
//!   requires a full Wave32 EXEC for every buffer instruction.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, Rejection, words};
use xenora_shader::{Architecture, CompileError, compile};

/// `s_waitcnt vmcnt(0)`.
const WAIT_READ: u32 = 0xbf8c_3f70;
/// `s_waitcnt_vscnt null, 0`.
const WAIT_WRITE: u32 = 0xbbfd_0000;
/// `s_endpgm`.
const END: u32 = 0xbf81_0000;
/// `buffer_load_dwordx2 v[data:data+1], vindex, s[0:3]`.
const LOAD_X2: u32 = 0xe034_2000;
/// `buffer_load_dwordx4 v[data:data+3], vindex, s[0:3]`.
const LOAD_X4: u32 = 0xe038_2000;
/// `buffer_store_dwordx2 v[data:data+1], vindex, s[4:7]`.
const STORE_X2: u32 = 0xe074_2000;
/// `buffer_store_dwordx4 v[data:data+3], vindex, s[4:7]`.
const STORE_X4: u32 = 0xe078_2000;
/// `buffer_atomic_cmpswap v[data:data+1], vindex, s[4:7]` (opcode 49).
const ATOMIC_CMPSWAP: u32 = 0xe0c4_2000;
/// `buffer_atomic_add vdata, vindex, s[4:7]` (opcode 50).
const ATOMIC_ADD: u32 = 0xe0c8_2000;
/// The GLC bit, bit 14, selects a returning atomic.
const GLC: u32 = 0x4000;
const INPUT_DESCRIPTOR: u32 = 0;
const OUTPUT_DESCRIPTOR: u32 = 4;

fn vop2(op: u32, dst: u32, src0: u32, vsrc1: u32) -> u32 {
    op << 25 | dst << 17 | vsrc1 << 9 | src0
}

const fn vgpr(n: u32) -> u32 {
    256 + n
}

/// `v_add_nc_u32 dst, a, b`, where `b` is the eight-bit VSRC1 selector. This
/// bounded form takes two unmodified VGPR sources only, so constants are
/// materialized with `v_mov_b32` first.
fn vadd(dst: u32, a: u32, b: u32) -> u32 {
    vop2(37, dst, vgpr(a), b)
}

/// `v_mov_b32 reg, inline` for an inline integer in 0..=64.
fn vmov_inline(reg: u32, value: u32) -> u32 {
    assert!(value <= 64);
    0x7e00_0200 | reg << 17 | (128 + value)
}

/// `v_lshlrev_b32 dst, shift, src`: the reversed form shifts `src` by the
/// count in SRC0, and the bounded form needs two unmodified VGPR sources
/// (VOP2 sets bit 8 of a VGPR SRC0 selector).
fn vshl(dst: u32, src: u32, shift: u32) -> u32 {
    vop2(26, dst, 0x100 | shift, src)
}

/// `v_mov_b32 reg, literal`.
fn vmov_literal(reg: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | reg << 17, value]
}

/// One MUBUF instruction word pair. The second word carries IDXEN, the data
/// register in bits 15:8, the resource descriptor base in bits 20:16 and the
/// index register in bits 7:0 (guide section 13.3.2).
fn mubuf(first: u32, index: u32, data: u32, resource: u32) -> [u32; 2] {
    [
        first,
        0x8000_0000 | (resource / 4) << 16 | data << 8 | index,
    ]
}

/// Deterministic input words: a Weyl-like multiply/xor pattern so that the
/// words are distinct and every component of a multi-word load matters.
fn input(len: usize) -> Vec<u32> {
    (0..len)
        .map(|index| {
            let index = index as u32;
            index.wrapping_mul(0x9e37_79b9) ^ 0x5a5a_5a5a
        })
        .collect()
}

fn load_program(first: u32, data: u32) -> Vec<u32> {
    let mut code = Vec::new();
    code.extend(mubuf(first, 0, data, INPUT_DESCRIPTOR));
    code.push(WAIT_READ);
    code
}

fn finish(code: &mut Vec<u32>, data: u32) {
    code.extend(mubuf(0xe070_2000, 0, data, OUTPUT_DESCRIPTOR));
    code.push(WAIT_WRITE);
    code.push(END);
}

fn load_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for len in [64usize, 40, 7] {
        let data = input(len);
        // v[2:3] = the addressed word pair; v4 = v2 + v3; store v4.
        let mut code = load_program(LOAD_X2, 2);
        code.push(vadd(4, 2, 3));
        finish(&mut code, 4);
        let expected = (0..len)
            .map(|lane| {
                data.get(lane)
                    .copied()
                    .unwrap_or(0)
                    .wrapping_add(data.get(lane + 1).copied().unwrap_or(0))
            })
            .collect();
        cases.push(Case {
            form: "buffer_load_dwordx2",
            family: "load",
            label: format!("buffer_load_dwordx2 len {len}"),
            code: words(&code),
            input: data.clone(),
            expected,
        });

        // v[4:7] = the addressed quad; v8 = the wrapping sum; store v8.
        let mut code = load_program(LOAD_X4, 4);
        code.push(vadd(8, 4, 5));
        code.push(vadd(8, 8, 6));
        code.push(vadd(8, 8, 7));
        finish(&mut code, 8);
        let expected = (0..len)
            .map(|lane| {
                (0..4).fold(0u32, |sum, component| {
                    sum.wrapping_add(data.get(lane + component).copied().unwrap_or(0))
                })
            })
            .collect();
        cases.push(Case {
            form: "buffer_load_dwordx4",
            family: "load",
            label: format!("buffer_load_dwordx4 len {len}"),
            code: words(&code),
            input: data.clone(),
            expected,
        });

        // Unaligned multiword loads: ISA §3.6.4 imposes no VGPR alignment
        // restriction on pair operations and §3.6.1 requires only an
        // in-range destination span, so odd (x2) and non-quad-aligned (x4)
        // data registers execute with the same component semantics.
        // v[3:4] = the addressed word pair; v6 = v3 + v4; store v6.
        let mut code = load_program(LOAD_X2, 3);
        code.push(vadd(6, 3, 4));
        finish(&mut code, 6);
        let expected = (0..len)
            .map(|lane| {
                data.get(lane)
                    .copied()
                    .unwrap_or(0)
                    .wrapping_add(data.get(lane + 1).copied().unwrap_or(0))
            })
            .collect();
        cases.push(Case {
            form: "buffer_load_dwordx2",
            family: "load",
            label: format!("buffer_load_dwordx2 unaligned data len {len}"),
            code: words(&code),
            input: data.clone(),
            expected,
        });

        // v[7:10] = the addressed quad; v12 = the wrapping sum; store v12.
        let mut code = load_program(LOAD_X4, 7);
        code.push(vadd(12, 7, 8));
        code.push(vadd(12, 12, 9));
        code.push(vadd(12, 12, 10));
        finish(&mut code, 12);
        let expected = (0..len)
            .map(|lane| {
                (0..4).fold(0u32, |sum, component| {
                    sum.wrapping_add(data.get(lane + component).copied().unwrap_or(0))
                })
            })
            .collect();
        cases.push(Case {
            form: "buffer_load_dwordx4",
            family: "load",
            label: format!("buffer_load_dwordx4 unaligned data len {len}"),
            code: words(&code),
            input: data,
            expected,
        });
    }
    cases
}

fn store_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for len in [64usize, 40] {
        let data = input(len);
        // v2 = lane + 1, v3 = lane + 2, index = lane * 2: the pair is disjoint
        // from every other lane's pair.
        let mut code = vec![
            vmov_inline(6, 1),
            vmov_inline(7, 2),
            vadd(2, 0, 6),
            vadd(3, 0, 7),
            vmov_inline(5, 1),
            vshl(4, 0, 5),
        ];
        code.extend(mubuf(STORE_X2, 4, 2, OUTPUT_DESCRIPTOR));
        code.push(WAIT_WRITE);
        code.push(END);
        let mut expected = vec![0u32; len];
        for lane in 0..32usize {
            let first = 2 * lane;
            if first < len {
                expected[first] = lane as u32 + 1;
            }
            if first + 1 < len {
                expected[first + 1] = lane as u32 + 2;
            }
        }
        cases.push(Case {
            form: "buffer_store_dwordx2",
            family: "store",
            label: format!("buffer_store_dwordx2 len {len}"),
            code: words(&code),
            input: data,
            expected,
        });
    }
    for len in [128usize, 40] {
        let data = input(len);
        // v4..v7 = lane + 1..lane + 4, index = lane * 4.
        let mut code = vec![
            vmov_inline(10, 1),
            vmov_inline(11, 2),
            vmov_inline(12, 3),
            vmov_inline(13, 4),
            vadd(4, 0, 10),
            vadd(5, 0, 11),
            vadd(6, 0, 12),
            vadd(7, 0, 13),
            vmov_inline(9, 2),
            vshl(8, 0, 9),
        ];
        code.extend(mubuf(STORE_X4, 8, 4, OUTPUT_DESCRIPTOR));
        code.push(WAIT_WRITE);
        code.push(END);
        let mut expected = vec![0u32; len];
        for lane in 0..32usize {
            for component in 0..4usize {
                let word = 4 * lane + component;
                if word < len {
                    expected[word] = lane as u32 + 1 + component as u32;
                }
            }
        }
        cases.push(Case {
            form: "buffer_store_dwordx4",
            family: "store",
            label: format!("buffer_store_dwordx4 len {len}"),
            code: words(&code),
            input: data,
            expected,
        });
    }
    cases
}

fn atomic_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    // Atomics use even output words (index = 2 * lane) and the mandatory
    // terminating store uses the odd neighbour (2 * lane + 1). Both lanes sets
    // are statically disjoint, which the compiler and both interpreters
    // require, and every written word is in range for a 64-word image.
    let indices = |code: &mut Vec<u32>| {
        code.push(vmov_inline(5, 1));
        code.push(vshl(4, 0, 5)); // v4 = 2 * lane
        code.push(vmov_inline(9, 1));
        code.push(vadd(6, 4, 9)); // v6 = 2 * lane + 1
    };
    let witness = |code: &mut Vec<u32>, value: u32| {
        code.extend(mubuf(0xe070_2000, 6, value, OUTPUT_DESCRIPTOR));
        code.push(WAIT_WRITE);
        code.push(END);
    };

    // Non-returning add: memory[2 * lane] becomes 0 + (lane + 1); the witness
    // store writes the same value to memory[2 * lane + 1].
    let mut code = Vec::new();
    indices(&mut code);
    code.push(vmov_inline(10, 1));
    code.push(vadd(2, 0, 10));
    code.extend(mubuf(ATOMIC_ADD, 4, 2, OUTPUT_DESCRIPTOR));
    code.push(WAIT_WRITE);
    witness(&mut code, 2);
    let mut expected = vec![0u32; 64];
    for lane in 0..32usize {
        expected[2 * lane] = lane as u32 + 1;
        expected[2 * lane + 1] = lane as u32 + 1;
    }
    cases.push(Case {
        form: "buffer_atomic_add",
        family: "atomic",
        label: "buffer_atomic_add".into(),
        code: words(&code),
        input: input(64),
        expected,
    });

    // Returning add: the destination receives the old word (zero) after
    // vmcnt(0); the atomic still writes lane + 1 at the even word.
    let mut code = Vec::new();
    indices(&mut code);
    code.push(vmov_inline(10, 1));
    code.push(vadd(2, 0, 10));
    code.extend(mubuf(ATOMIC_ADD | GLC, 4, 2, OUTPUT_DESCRIPTOR));
    code.push(WAIT_READ);
    witness(&mut code, 2);
    let mut expected = vec![0u32; 64];
    for lane in 0..32usize {
        expected[2 * lane] = lane as u32 + 1;
        expected[2 * lane + 1] = 0;
    }
    cases.push(Case {
        form: "buffer_atomic_add",
        family: "atomic",
        label: "buffer_atomic_add returning".into(),
        code: words(&code),
        input: input(64),
        expected,
    });

    // Out-of-range atomics: a 34-word image leaves lanes 17..31 partly or
    // wholly outside it. An atomic with no backing word has no effect, and a
    // returning out-of-range atomic yields zero; the witness store drops only
    // the components it cannot write.
    for returning in [false, true] {
        let mut code = Vec::new();
        indices(&mut code);
        code.push(vmov_inline(10, 1));
        code.push(vadd(2, 0, 10));
        let mut first = ATOMIC_ADD;
        if returning {
            first |= GLC;
        }
        code.extend(mubuf(first, 4, 2, OUTPUT_DESCRIPTOR));
        code.push(if returning { WAIT_READ } else { WAIT_WRITE });
        witness(&mut code, 2);
        let mut expected = vec![0u32; 34];
        for lane in 0..32usize {
            let even = 2 * lane;
            let odd = even + 1;
            if even < 34 {
                expected[even] = lane as u32 + 1;
            }
            if odd < 34 {
                expected[odd] = if returning { 0 } else { lane as u32 + 1 };
            }
        }
        cases.push(Case {
            form: "buffer_atomic_add",
            family: "atomic",
            label: format!(
                "buffer_atomic_add out of range{}",
                if returning { " returning" } else { "" }
            ),
            code: words(&code),
            input: input(34),
            expected,
        });
    }

    const SOURCE: u32 = 0x1234_5678;
    for (compare, expected_word, label) in [
        (0u32, SOURCE, "cmpswap equal"),
        (0xdead_beef, 0u32, "cmpswap unequal"),
    ] {
        for returning in [false, true] {
            let mut code = Vec::new();
            indices(&mut code);
            code.extend(vmov_literal(2, SOURCE));
            code.extend(vmov_literal(3, compare));
            let mut first = ATOMIC_CMPSWAP;
            if returning {
                first |= GLC;
            }
            code.extend(mubuf(first, 4, 2, OUTPUT_DESCRIPTOR));
            code.push(if returning { WAIT_READ } else { WAIT_WRITE });
            // The witness store reuses the data VGPR: the old word for a
            // returning form, the untouched source for a non-returning form.
            witness(&mut code, 2);
            let mut expected = vec![0u32; 64];
            for lane in 0..32usize {
                expected[2 * lane] = expected_word;
                expected[2 * lane + 1] = if returning { 0 } else { SOURCE };
            }
            cases.push(Case {
                form: "buffer_atomic_cmpswap",
                family: "atomic",
                label: format!(
                    "buffer_atomic_cmpswap {label}{}",
                    if returning { " returning" } else { "" }
                ),
                code: words(&code),
                input: input(64),
                expected,
            });
        }
    }
    cases
}

fn cases() -> Vec<Case> {
    let mut cases = load_cases();
    cases.extend(store_cases());
    cases.extend(atomic_cases());
    cases
}

#[test]
fn mubuf_multiword_atomic_matches_the_guide() {
    let cases = cases();
    assert_eq!(cases.len(), 24);
    for case in &cases {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
        assert_eq!(
            xenora_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "reference: {}",
            case.label
        );
        assert_eq!(
            independent_ref::execute(&case.code, &case.input).unwrap(),
            case.expected,
            "independent: {}",
            case.label
        );
    }
    eprintln!(
        "mubuf_multiword_atomic: {} cases per CPU interpreter",
        cases.len()
    );
}

fn rejections() -> Vec<Rejection> {
    let mut out = Vec::new();
    // An atomic must use the output descriptor s[4:7] and an even data pair;
    // a multiword store must use an even (x2) or quad-aligned (x4) register
    // in this bounded subset. Multiword loads have no VGPR alignment
    // restriction (ISA §§3.6.1/3.6.4) and are covered as positive cases in
    // `load_cases` with odd and non-quad-aligned data registers.
    for (label, code) in [
        (
            "atomic_add on the input descriptor",
            mubuf(ATOMIC_ADD, 0, 2, INPUT_DESCRIPTOR).to_vec(),
        ),
        (
            "cmpswap with an odd data register",
            mubuf(ATOMIC_CMPSWAP, 0, 3, OUTPUT_DESCRIPTOR).to_vec(),
        ),
        (
            "dwordx4 store with a misaligned data register",
            mubuf(STORE_X4, 0, 2, OUTPUT_DESCRIPTOR).to_vec(),
        ),
    ] {
        out.push(Rejection {
            family: "mubuf multiword atomic",
            truncated: false,
            label: label.into(),
            code: words(&code),
            offset: 0,
        });
    }
    out
}

#[test]
fn mubuf_multiword_atomic_rejects_excluded_encodings() {
    let rejections = rejections();
    assert_eq!(rejections.len(), 3);
    let failures = harness::check_rejected(&rejections);
    failures.assert_none("excluded multi-word or atomic MUBUF encodings were accepted");
    eprintln!(
        "mubuf_multiword_atomic: {} rejections per CPU interpreter/compiler",
        rejections.len()
    );
}

#[test]
fn mubuf_multiword_atomic_rejects_incomplete_exec() {
    let mut code = vec![0xbefe_0381]; // s_mov_b32 exec_lo, 1
    code.extend(mubuf(ATOMIC_ADD, 0, 2, OUTPUT_DESCRIPTOR));
    code.push(WAIT_WRITE);
    code.push(END);
    let code = words(&code);
    assert!(matches!(
        compile(Architecture::Gfx1030, &code),
        Err(CompileError::Verify { .. })
    ));
    assert!(xenora_ref::execute(&code, &input(64)).is_err());
    assert!(independent_ref::execute(&code, &input(64)).is_err());
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn mubuf_multiword_atomic_matches_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "mubuf_multiword_atomic: {} Metal cases in {programs} programs",
        cases.len()
    );
}
