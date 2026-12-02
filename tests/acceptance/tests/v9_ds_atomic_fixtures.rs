// SPDX-License-Identifier: GPL-3.0-or-later

//! Acceptance evidence for the checked-in data-share atomic fixtures: the
//! reduction family (every lane applies the same atomic into the shared word
//! at address zero) and the return-copy family (every lane applies the atomic
//! to its own disjoint dword and combines the readback with the returned old
//! value).
//!
//! The expected words are hand-derived from the fixture listings and the
//! public RDNA 2 ISA guide LDS atomic definitions, never from the reference
//! interpreter, the compiler or the decoder:
//!
//! - `and`/`or`/`xor` apply the bitwise operation;
//! - `sub` wraps `mem - operand`, `rsub` wraps `operand - mem`;
//! - `inc` increments while `mem < operand` and wraps to zero otherwise;
//! - `dec` decrements while `1 <= mem <= operand` and wraps to the operand
//!   otherwise;
//! - `max`/`min` take the signed or unsigned extreme;
//! - `wrxchg` writes the operand and returns the old value.
//!
//! Reduction fixtures seed the shared word through the per-lane disjoint
//! writes (the lane whose input bits 18..22 select dword zero seeds address
//! zero) or leave the zeroed memory untouched, then fold either the full lane
//! inputs (`and`/`or`/`xor`/`sub`/`max`/`min`, all order-independent) or the
//! stripped inputs identical across lanes (`rsub`/`inc`/`dec`, applied as the
//! same state transition 32 times). Return-copy fixtures seed a per-lane
//! disjoint dword, apply the atomic once with the full lane input, and emit
//! `readback ^ returned` per lane.
//!
//! `the_ds_atomic_fixtures_match_the_hand_derived_output` is the headless CPU
//! case; `the_ds_atomic_fixtures_match_on_native_metal` is the ignored Metal
//! case.

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const LANES: u32 = 32;

/// Bits 18 through 22 carry the lane index so the per-lane disjoint writes
/// land on distinct dwords; the remaining bits are identical across lanes.
const OPERAND: u32 = 0x8003_15a7;
const ADDRESS_BITS: u32 = 0x007c_0000;
/// Seed written by the arithmetic return-copy and reduction fixtures.
const SEED: u32 = 0x8000_0001;

#[derive(Clone, Copy, PartialEq)]
enum Op {
    And,
    Or,
    Xor,
    Sub,
    Rsub,
    Inc,
    Dec,
    MaxI32,
    MaxU32,
    MinI32,
    MinU32,
    Wrxchg,
}

fn apply(op: Op, mem: u32, operand: u32) -> u32 {
    match op {
        Op::And => mem & operand,
        Op::Or => mem | operand,
        Op::Xor => mem ^ operand,
        Op::Sub => mem.wrapping_sub(operand),
        Op::Rsub => operand.wrapping_sub(mem),
        Op::Inc => {
            if mem < operand {
                mem + 1
            } else {
                0
            }
        }
        Op::Dec => {
            if (1..=operand).contains(&mem) {
                mem - 1
            } else {
                operand
            }
        }
        Op::MaxI32 => (mem as i32).max(operand as i32) as u32,
        Op::MaxU32 => mem.max(operand),
        Op::MinI32 => (mem as i32).min(operand as i32) as u32,
        Op::MinU32 => mem.min(operand),
        Op::Wrxchg => operand,
    }
}

fn input() -> Vec<u32> {
    (0..LANES).map(|lane| (lane << 18) | OPERAND).collect()
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    expected: fn() -> Vec<u32>,
}

/// Reduction oracle: fold the per-lane effective operand into the seeded
/// shared word. `stripped` selects the fixtures that clear input bits 18..22
/// before the atomic, making every operand identical; the remaining fixtures
/// fold the full inputs and are order-independent.
fn reduction(op: Op, seed: u32, stripped: bool) -> Vec<u32> {
    let mut mem = seed;
    for lane in 0..LANES {
        let full = (lane << 18) | OPERAND;
        let operand = if stripped { full & !ADDRESS_BITS } else { full };
        mem = apply(op, mem, operand);
    }
    vec![mem; LANES as usize]
}

/// Return-copy oracle: one atomic per lane at the lane's own dword; the kernel
/// emits `readback ^ returned`, where the readback is the new memory value and
/// the returned value is the seed.
fn copy(op: Op, seed: u32) -> Vec<u32> {
    (0..LANES)
        .map(|lane| {
            let operand = (lane << 18) | OPERAND;
            apply(op, seed, operand) ^ seed
        })
        .collect()
}

macro_rules! cases {
    ($($name:literal => $body:expr,)*) => {
        vec![$(Case {
            name: $name,
            bytes: include_bytes!(concat!("../../../fixtures/rdna2/", $name, ".bin")),
            expected: || $body,
        },)*]
    };
}

fn cases() -> Vec<Case> {
    cases![
        "ds-and-b32-reduction" => reduction(Op::And, 0xffff_ffff, false),
        "ds-or-b32-reduction" => reduction(Op::Or, 0, false),
        "ds-xor-b32-reduction" => reduction(Op::Xor, 0, false),
        "ds-sub-u32-reduction" => reduction(Op::Sub, SEED, false),
        "ds-rsub-u32-reduction" => reduction(Op::Rsub, SEED, true),
        "ds-inc-u32-reduction" => reduction(Op::Inc, SEED, true),
        "ds-dec-u32-reduction" => reduction(Op::Dec, SEED, true),
        "ds-max-i32-reduction" => reduction(Op::MaxI32, 0x8000_0000, false),
        "ds-max-u32-reduction" => reduction(Op::MaxU32, 0, false),
        "ds-min-i32-reduction" => reduction(Op::MinI32, 0x7fff_ffff, false),
        "ds-min-u32-reduction" => reduction(Op::MinU32, 0xffff_ffff, false),
        "ds-and-rtn-b32-copy" => copy(Op::And, 0xffff_ffff),
        "ds-or-rtn-b32-copy" => copy(Op::Or, 0x5555_5555),
        "ds-xor-rtn-b32-copy" => copy(Op::Xor, 0x5555_5555),
        "ds-sub-rtn-u32-copy" => copy(Op::Sub, SEED),
        "ds-rsub-rtn-u32-copy" => copy(Op::Rsub, SEED),
        "ds-inc-rtn-u32-copy" => copy(Op::Inc, SEED),
        "ds-dec-rtn-u32-copy" => copy(Op::Dec, SEED),
        "ds-max-rtn-i32-copy" => copy(Op::MaxI32, SEED),
        "ds-max-rtn-u32-copy" => copy(Op::MaxU32, SEED),
        "ds-min-rtn-i32-copy" => copy(Op::MinI32, SEED),
        "ds-min-rtn-u32-copy" => copy(Op::MinU32, SEED),
        "ds-wrxchg-rtn-b32-copy" => copy(Op::Wrxchg, SEED),
    ]
}

#[test]
fn the_ds_atomic_fixtures_match_the_hand_derived_output() {
    let data = input();
    for case in cases() {
        let expected = (case.expected)();
        let actual = xenora_ref::execute(case.bytes, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} words", case.name, expected.len());
    }
}

#[test]
#[ignore = "requires a native Metal device; run scripts/test-gpu.sh"]
fn the_ds_atomic_fixtures_match_on_native_metal() {
    assert_eq!(std::env::var("MTL_DEBUG_LAYER").as_deref(), Ok("1"));
    assert_eq!(std::env::var("MTL_SHADER_VALIDATION").as_deref(), Ok("1"));
    let gpu = xenora_metal::NativeCompute::new().expect("native Metal device");
    let data = input();
    for case in cases() {
        let compiled = compile(Architecture::Gfx1030, case.bytes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        let expected = (case.expected)();
        let actual = gpu
            .run_words_zeroed(&compiled.msl, ENTRY_POINT, &data)
            .unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
        assert_eq!(actual, expected, "{}", case.name);
        eprintln!("{}: {} Metal words", case.name, expected.len());
    }
}
