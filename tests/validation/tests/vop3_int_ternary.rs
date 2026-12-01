// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave32 VOP3A three-input integer forms. Expected values
//! are written from AMD RDNA 2 ISA guide 12.12, printed pages 169-171, 181 and 185,
//! and the encoding checks
//! from guide 13.3.4 and the pinned machine-readable ISA. No production table
//! or interpreter supplies an expectation here.

#[path = "operand_domains/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "../independent_ref.rs"]
mod independent_ref;

use harness::{Case, words};
use xenora_shader::{Architecture, CompileError, compile};

const FORMS: [(u32, &str); 17] = [
    (328, "v_bfe_u32"),
    (329, "v_bfe_i32"),
    (330, "v_bfi_b32"),
    (334, "v_alignbit_b32"),
    (335, "v_alignbyte_b32"),
    (338, "v_min3_i32"),
    (339, "v_min3_u32"),
    (341, "v_max3_i32"),
    (342, "v_max3_u32"),
    (344, "v_med3_i32"),
    (345, "v_med3_u32"),
    (838, "v_lshl_add_u32"),
    (839, "v_add_lshl_u32"),
    (877, "v_add3_u32"),
    (879, "v_lshl_or_b32"),
    (881, "v_and_or_b32"),
    (882, "v_or3_b32"),
];

/// `(b, c)` constants held in v255 and v254. They include shift-count edges,
/// disjoint and overlapping bit sets, sign bits and zero.
const CONSTANTS: [(u32, u32); 6] = [
    (0, 0),
    (0, 8),
    (1, 3),
    (31, 0x8000_0000),
    (0xffff_ffff, 0x0f0f_0f0f),
    (0x8000_0001, 0x7fff_ffff),
];
const MASKS: [u32; 4] = [u32::MAX, 0x5555_5555, 0x8000_0001, 0];
const INPUTS: [u32; 8] = [0, 1, 2, 31, 32, 0x00f0_0f0f, 0x8000_0000, u32::MAX];
const OLD: u32 = 0xabad_1dea;

fn expected(op: u32, a: u32, b: u32, c: u32) -> u32 {
    match op {
        // D.u = S0.u + S1.u + S2.u, modulo 2^32.
        877 => ((u64::from(a) + u64::from(b) + u64::from(c)) & 0xffff_ffff) as u32,
        // D.u = (S0.u << S1.u[4:0]) | S2.u.
        879 => (((u64::from(a) << (b & 0x1f)) & 0xffff_ffff) as u32) | c,
        // D.u = (S0.u & S1.u) | S2.u.
        881 => (a & b) | c,
        // D.u = S0.u | S1.u | S2.u.
        882 => a | b | c,
        // D.u = (S0.u >> S1.u[4:0]) & ((1 << S2.u[4:0]) - 1).
        328 => (a >> (b & 0x1f)) & ((1_u32 << (c & 0x1f)) - 1),
        // tmp = (S0.i >> S1.u[4:0]) & ((1 << S2.u[4:0]) - 1), then
        // D.i = signext_from_bit(tmp, S2.u[4:0]). Width zero yields zero.
        329 => {
            let width = c & 0x1f;
            if width == 0 {
                0
            } else {
                let field = (((a as i32) >> (b & 0x1f)) as u32) & ((1_u32 << width) - 1);
                let sign = 1_u32 << (width - 1);
                (field ^ sign).wrapping_sub(sign)
            }
        }
        // D.u = (S0.u & S1.u) | (~S0.u & S2.u).
        330 => (a & b) | (!a & c),
        // D.u = ({S0, S1} >> S2[4:0])[31:0], S0 high and S1 low.
        334 => ((((u64::from(a)) << 32) | u64::from(b)) >> (c & 31)) as u32,
        // D.u = ({S0, S1} >> (8 * S2[4:0]))[31:0], S0 high and S1 low;
        // shifting the finite 64-bit concatenation by 64 or more yields zero.
        335 => {
            let shift = 8 * (c & 31);
            if shift >= 64 {
                0
            } else {
                ((((u64::from(a)) << 32) | u64::from(b)) >> shift) as u32
            }
        }
        // D.u = (S0.u << S1.u[4:0]) + S2.u.
        838 => (a << (b & 0x1f)).wrapping_add(c),
        // D.u = (S0.u + S1.u) << S2.u[4:0].
        839 => a.wrapping_add(b) << (c & 0x1f),
        // D.i = MIN3_I32(S0.i, S1.i, S2.i); D.u likewise unsigned.
        338 => (a as i32).min(b as i32).min(c as i32) as u32,
        339 => a.min(b).min(c),
        // D.i = MAX3_I32(S0.i, S1.i, S2.i); D.u likewise unsigned.
        341 => (a as i32).max(b as i32).max(c as i32) as u32,
        342 => a.max(b).max(c),
        // Guide median pseudocode. For a total integer order this is the middle
        // value; operand-position ties cannot change that value.
        344 => {
            let (x, y) = ((a as i32).min(b as i32), (a as i32).max(b as i32));
            x.max(y.min(c as i32)) as u32
        }
        345 => {
            let (x, y) = (a.min(b), a.max(b));
            x.max(y.min(c))
        }
        _ => unreachable!("test only uses the listed forms"),
    }
}

/// VOP3A: OP 25:16, VDST 7:0 and three 9-bit VGPR selectors in the second word.
fn vop3(op: u32, dst: u32, a: u32, b: u32, c: u32) -> [u32; 2] {
    [
        0xd400_0000 | op << 16 | dst,
        (256 + a) | (256 + b) << 9 | (256 + c) << 18,
    ]
}

fn vmov(dst: u32, value: u32) -> [u32; 2] {
    [0x7e00_02ff | dst << 17, value]
}

fn smov(dst: u32, value: u32) -> [u32; 2] {
    [0xbe80_03ff | dst << 16, value]
}

fn setup(b: u32, c: u32, exec: u32, scc: bool) -> Vec<u32> {
    let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70]; // load v1
    code.extend(vmov(255, b));
    code.extend(vmov(254, c));
    code.extend(vmov(2, OLD));
    code.extend(smov(106, 0x1357_9bdf));
    code.push(if scc { 0xbf06_8080 } else { 0xbf06_8180 });
    code.extend(smov(126, exec));
    code
}

fn finish(mut code: Vec<u32>, dst: u32) -> Vec<u8> {
    // Restore EXEC, read D and VCC_LO, and XOR in v1 when SCC is set.
    code.extend([
        0xbefe_03c1,
        0x7e04_0300 | dst,
        0x7e0c_026a,
        0x3a04_0506,
        0xbf84_0001,
        0x3a04_0501,
        0xe070_2000,
        0x8001_0200,
        0xbbfd_0000,
        0xbf81_0000,
    ]);
    words(&code)
}

fn bfe_full_grid_cases() -> Vec<Case> {
    let mut cases = Vec::with_capacity(8);
    for (op, name) in [(328u32, "v_bfe_u32"), (329u32, "v_bfe_i32")] {
        for source in [0u32, 0xffff_ffff, 0xaaaa_aaaa, 0x8000_0000] {
            let input: Vec<u32> = (0u32..1024)
                .map(|i| {
                    let width = i / 32;
                    let offset = i % 32;
                    (width << 5) | offset | 0xa5a5_fc00
                })
                .collect();
            let expected_output: Vec<u32> = input
                .iter()
                .map(|&packed| expected(op, source, packed, packed >> 5))
                .collect();
            let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
            code.push(0x7e06_0285); // v_mov_b32 v3, 5
            code.push(0x2c08_0303); // v_lshrrev_b32 v4, v3, v1
            code.extend(vmov(5, source));
            code.extend(vop3(op, 2, 5, 1, 4));
            code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
            cases.push(Case {
                form: name,
                family: "vop3 integer ternary",
                label: format!("{name} full-grid width/offset, source={source:#x}"),
                code: words(&code),
                input,
                expected: expected_output,
            });
        }
    }
    cases
}

fn shift_add_runtime_cases() -> Vec<Case> {
    let mut shifts = Vec::with_capacity(71);
    for shift in 0u32..32 {
        shifts.push(shift);
    }
    for shift in 0u32..32 {
        shifts.push(0x8000_0000 | shift);
    }
    for shift in [0u32, 1, 7, 15, 16, 30, 31] {
        shifts.push(0xffff_ffe0 | shift);
    }
    assert_eq!(shifts.len(), 71);

    let pairs: [(u32, u32); 4] = [
        (1, 0),
        (0x8000_0000, 1),
        (u32::MAX, 1),
        (0xaaaa_aaaa, 0x5555_5556),
    ];
    let mut cases = Vec::with_capacity(8);
    for (op, name) in [(838u32, "v_lshl_add_u32"), (839u32, "v_add_lshl_u32")] {
        for (a, addend) in pairs {
            let mut code = vec![0xe030_2000, 0x8000_0100, 0xbf8c_3f70];
            code.extend(vmov(3, a));
            code.extend(vmov(4, addend));
            let (inst, expected_output): ([u32; 2], Vec<u32>) = if op == 838 {
                (
                    vop3(op, 2, 3, 1, 4),
                    shifts
                        .iter()
                        .map(|&shift| expected(op, a, shift, addend))
                        .collect(),
                )
            } else {
                (
                    vop3(op, 2, 3, 4, 1),
                    shifts
                        .iter()
                        .map(|&shift| expected(op, a, addend, shift))
                        .collect(),
                )
            };
            code.extend(inst);
            code.extend([0xe070_2000, 0x8001_0200, 0xbbfd_0000, 0xbf81_0000]);
            cases.push(Case {
                form: name,
                family: "vop3 integer ternary",
                label: format!("{name} runtime shift cover, a={a:#x}, addend={addend:#x}"),
                code: words(&code),
                input: shifts.clone(),
                expected: expected_output,
            });
        }
    }
    cases
}

fn bfi_runtime_selector_cases() -> Vec<Case> {
    let mut inputs = Vec::with_capacity(70);
    inputs.push(0u32);
    inputs.push(u32::MAX);
    for bit in 0..32u32 {
        inputs.push(1u32 << bit);
    }
    for bit in 0..32u32 {
        inputs.push(!(1u32 << bit));
    }
    inputs.extend([
        0x1234_5678u32,
        0x8765_4321u32,
        0xf0e1_d2c3u32,
        0x0f1e_2d3cu32,
    ]);
    assert_eq!(inputs.len(), 70);

    let pairs: [(&str, u32, u32); 4] = [
        ("complementary", 0xffff_0000u32, 0x0000_ffffu32),
        ("equal", 0xa5a5_5a5au32, 0xa5a5_5a5au32),
        ("nontrivial-deadbeef", 0xdead_beefu32, 0x1357_9bdfu32),
        ("nontrivial-boundary", 0x8000_0001u32, 0x7fff_fffeu32),
    ];
    let exec_masks: [(&str, u32); 3] = [
        ("full", 0xffff_ffffu32),
        ("alternating", 0xa5a5_a5a5u32),
        ("boundary", 0x8000_0001u32),
    ];

    let mut cases = Vec::with_capacity(12);
    for (pattern, selected, unselected) in pairs {
        for (exec_name, exec) in exec_masks {
            let mut code = setup(selected, unselected, exec, false);
            code.extend(vop3(330, 1, 1, 255, 254));
            let expected_output = inputs
                .iter()
                .enumerate()
                .map(|(lane, &selector)| {
                    let d = if exec & (1 << (lane % 32)) != 0 {
                        let mut active = 0u32;
                        for bit in 0..32u32 {
                            let mask = 1u32 << bit;
                            let chosen = if selector & mask != 0 {
                                selected & mask
                            } else {
                                unselected & mask
                            };
                            active |= chosen;
                        }
                        active
                    } else {
                        selector
                    };
                    d ^ 0x1357_9bdfu32
                })
                .collect();
            cases.push(Case {
                form: "v_bfi_b32",
                family: "vop3 integer ternary",
                label: format!(
                    "v_bfi_b32 runtime selector, {pattern}, selected={selected:#x}, unselected={unselected:#x}, EXEC={exec:#x} ({exec_name})"
                ),
                code: finish(code, 1),
                input: inputs.clone(),
                expected: expected_output,
            });
        }
    }
    cases
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (op, name) in FORMS {
        for (b, c) in CONSTANTS {
            for (dst, src0, src1, src2) in [
                (2, 1, 255, 254),
                (2, 255, 1, 254),
                (2, 254, 255, 1),
                (1, 1, 255, 254),
                (255, 1, 255, 254),
                (254, 255, 254, 1),
            ] {
                for exec in MASKS {
                    for lanes in [7, 32, 45] {
                        let scc = dst == 255;
                        let mut code = setup(b, c, exec, scc);
                        code.extend(vop3(op, dst, src0, src1, src2));
                        let input: Vec<_> = INPUTS.into_iter().cycle().take(lanes).collect();
                        let expected_output = input
                            .iter()
                            .enumerate()
                            .map(|(lane, &x)| {
                                let read = |reg| match reg {
                                    1 => x,
                                    255 => b,
                                    254 => c,
                                    _ => unreachable!(),
                                };
                                // Guide 3.3: a disabled lane retains its VGPR.
                                let d = if exec & (1 << (lane % 32)) != 0 {
                                    expected(op, read(src0), read(src1), read(src2))
                                } else {
                                    match dst {
                                        1 => x,
                                        255 => b,
                                        254 => c,
                                        _ => OLD,
                                    }
                                };
                                d ^ 0x1357_9bdf ^ if scc { x } else { 0 }
                            })
                            .collect();
                        cases.push(Case {
                            form: name,
                            family: "vop3 integer ternary",
                            label: format!(
                                "{name} v{dst}, v{src0}, v{src1}, v{src2} ({b:#x}, {c:#x}), EXEC={exec:#x}, {lanes} lanes"
                            ),
                            code: finish(code, dst),
                            input,
                            expected: expected_output,
                        });
                    }
                }
            }
        }
    }

    cases.extend(bfe_full_grid_cases());
    cases.extend(shift_add_runtime_cases());
    cases.extend(bfi_runtime_selector_cases());

    // The overlap reads the add result. Lanes 8–11 read the original v2.
    let mut code = setup(33, 0x8000_0001, 0x00ff, false);
    code.extend(vop3(877, 2, 1, 255, 254)); // v_add3_u32 wraps to 0x21
    code.extend(smov(126, 0x0f0f));
    code.extend(vop3(879, 2, 2, 255, 254)); // v_lshl_or_b32 shifts by 33 & 31
    // Include finish's XOR with the unchanged VCC in each literal.
    let mut expected = vec![0xb8fa_8635; 32]; // inactive in both operations
    expected[..4].fill(0x9357_9b9c); // active in both operations
    expected[4..8].fill(0x1357_9bfe); // active only in the add
    expected[8..12].fill(0xc40d_a00a); // active only in the shift
    cases.push(Case {
        form: "v_add3_u32 and v_lshl_or_b32",
        family: "vop3 integer ternary",
        label: "dependent VOP3 ternaries under overlapping EXEC masks".into(),
        code: finish(code, 2),
        input: vec![0x7fff_ffff; 32],
        expected,
    });

    cases
}

fn rejections() -> Vec<(String, Vec<u8>, usize)> {
    let mut all = Vec::new();
    for (op, name) in FORMS {
        let setup = setup(7, 3, u32::MAX, false);
        let offset = setup.len() * 4;
        let [head, tail] = vop3(op, 2, 1, 255, 254);
        let mut push = |label: String, alu: &[u32]| {
            let mut code = setup.clone();
            code.extend(alu);
            all.push((label, words(&code), offset));
        };
        // ABS, OP_SEL and CLAMP in word 0. OMOD and NEG in word 1.
        for bit in 8..16 {
            push(
                format!("{name} first modifier bit {bit}"),
                &[head | 1 << bit, tail],
            );
        }
        for bit in 27..32 {
            push(
                format!("{name} second modifier bit {bit}"),
                &[head, tail | 1 << bit],
            );
        }
        // Every non-VGPR selector in each of the three source positions.
        for selector in 0..256u32 {
            push(
                format!("{name} src0 selector {selector}"),
                &[head, (tail & !0x1ff) | selector],
            );
            push(
                format!("{name} src1 selector {selector}"),
                &[head, (tail & !(0x1ff << 9)) | selector << 9],
            );
            push(
                format!("{name} src2 selector {selector}"),
                &[head, (tail & !(0x1ff << 18)) | selector << 18],
            );
        }
        push(format!("{name} truncated"), &[head]);
    }
    all
}

fn failures(
    cases: &[Case],
    execute: impl Fn(&[u8], &[u32]) -> Result<Vec<u32>, String>,
) -> Vec<String> {
    cases
        .iter()
        .filter_map(|case| {
            let output = execute(&case.code, &case.input);
            (output.as_deref().ok() != Some(case.expected.as_slice()))
                .then(|| format!("  {}: {output:?}", case.label))
        })
        .collect()
}

fn checked_cases() -> Vec<Case> {
    let cases = cases();
    assert_eq!(cases.len(), 17 * 6 * 6 * 4 * 3 + 1 + 8 + 8 + 12);
    cases
}

#[test]
fn integer_ternaries_match_the_guide_on_the_reference() {
    let cases = checked_cases();
    let failed = failures(&cases, |code, input| {
        xenora_ref::execute(code, input).map_err(|error| format!("{error:?}"))
    });
    assert!(
        failed.is_empty(),
        "reference disagrees:\n{}",
        failed.join("\n")
    );
    eprintln!("vop3_int_ternary: {} reference cases", cases.len());
}

#[test]
fn integer_ternaries_match_the_guide_on_the_independent_interpreter() {
    let cases = checked_cases();
    let failed = failures(&cases, independent_ref::execute);
    assert!(
        failed.is_empty(),
        "independent disagrees:\n{}",
        failed.join("\n")
    );
    eprintln!("vop3_int_ternary: {} independent cases", cases.len());
}

#[test]
fn unsupported_integer_ternary_encodings_are_refused() {
    let rejections = rejections();
    assert_eq!(rejections.len(), 17 * (13 + 3 * 256 + 1));
    let input = INPUTS;
    for (label, code, offset) in &rejections {
        match xenora_ref::execute(code, &input) {
            Ok(_) => panic!("reference accepted {label}"),
            Err(error) => assert_eq!(error.offset, *offset, "reference: {label}: {error:?}"),
        }
        match independent_ref::execute(code, &input) {
            Ok(_) => panic!("independent accepted {label}"),
            Err(error) => assert!(
                error.starts_with(&format!("{offset:#x}:")),
                "independent: {label}: {error}"
            ),
        }
        let at = match compile(Architecture::Gfx1030, code) {
            Err(CompileError::Decode(error)) => error.offset,
            other => panic!("compiler did not reject {label}: {other:?}"),
        };
        assert_eq!(at, *offset, "compiler: {label}");
    }
    eprintln!("vop3_int_ternary: {} rejections", rejections.len());
}

#[test]
fn compiler_matches_the_integer_ternary_operand_domain() {
    for case in &checked_cases() {
        compile(Architecture::Gfx1030, &case.code)
            .unwrap_or_else(|error| panic!("compiler rejected {}: {error:?}", case.label));
    }
}

#[test]
#[ignore = "requires a native Metal device with API and shader validation"]
fn integer_ternaries_match_the_guide_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let cases = checked_cases();
    let (failures, programs) = harness::check_metal(&cases);
    failures.assert_none("native Metal disagrees with the guide");
    eprintln!(
        "vop3_int_ternary: {} Metal cases in {programs} programs",
        cases.len()
    );
}
