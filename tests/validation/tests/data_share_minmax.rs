// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "../independent_ref.rs"]
mod independent_ref;

use xenora_shader::{Architecture, ENTRY_POINT, compile};

const DS_MIN_I32_REDUCTION: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-min-i32-reduction.bin");
const DS_MAX_I32_REDUCTION: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-max-i32-reduction.bin");
const DS_MIN_U32_REDUCTION: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-min-u32-reduction.bin");
const DS_MAX_U32_REDUCTION: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-max-u32-reduction.bin");
const DS_MIN_RTN_I32_COPY: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-min-rtn-i32-copy.bin");
const DS_MAX_RTN_I32_COPY: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-max-rtn-i32-copy.bin");
const DS_MIN_RTN_U32_COPY: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-min-rtn-u32-copy.bin");
const DS_MAX_RTN_U32_COPY: &[u8] =
    include_bytes!("../../../fixtures/rdna2/ds-max-rtn-u32-copy.bin");

const TEST_SIZES: [usize; 12] = [1, 7, 31, 32, 33, 63, 64, 65, 123, 257, 1024, 4096];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DsOp {
    MinI32,
    MaxI32,
    MinU32,
    MaxU32,
    MinRtnI32,
    MaxRtnI32,
    MinRtnU32,
    MaxRtnU32,
}

impl DsOp {
    fn code(self) -> &'static [u8] {
        match self {
            Self::MinI32 => DS_MIN_I32_REDUCTION,
            Self::MaxI32 => DS_MAX_I32_REDUCTION,
            Self::MinU32 => DS_MIN_U32_REDUCTION,
            Self::MaxU32 => DS_MAX_U32_REDUCTION,
            Self::MinRtnI32 => DS_MIN_RTN_I32_COPY,
            Self::MaxRtnI32 => DS_MAX_RTN_I32_COPY,
            Self::MinRtnU32 => DS_MIN_RTN_U32_COPY,
            Self::MaxRtnU32 => DS_MAX_RTN_U32_COPY,
        }
    }

    fn is_returning(self) -> bool {
        matches!(
            self,
            Self::MinRtnI32 | Self::MaxRtnI32 | Self::MinRtnU32 | Self::MaxRtnU32
        )
    }

    fn is_signed(self) -> bool {
        matches!(
            self,
            Self::MinI32 | Self::MaxI32 | Self::MinRtnI32 | Self::MaxRtnI32
        )
    }

    fn is_min(self) -> bool {
        matches!(
            self,
            Self::MinI32 | Self::MinU32 | Self::MinRtnI32 | Self::MinRtnU32
        )
    }

    fn identity(self) -> u32 {
        match self {
            Self::MinI32 | Self::MinRtnI32 => 0x7fff_ffff,
            Self::MaxI32 | Self::MaxRtnI32 => 0x8000_0000,
            Self::MinU32 | Self::MinRtnU32 => 0xffff_ffff,
            Self::MaxU32 | Self::MaxRtnU32 => 0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MinI32 => "ds_min_i32_reduction",
            Self::MaxI32 => "ds_max_i32_reduction",
            Self::MinU32 => "ds_min_u32_reduction",
            Self::MaxU32 => "ds_max_u32_reduction",
            Self::MinRtnI32 => "ds_min_rtn_i32_copy",
            Self::MaxRtnI32 => "ds_max_rtn_i32_copy",
            Self::MinRtnU32 => "ds_min_rtn_u32_copy",
            Self::MaxRtnU32 => "ds_max_rtn_u32_copy",
        }
    }
}

const ALL_OPS: [DsOp; 8] = [
    DsOp::MinI32,
    DsOp::MaxI32,
    DsOp::MinU32,
    DsOp::MaxU32,
    DsOp::MinRtnI32,
    DsOp::MaxRtnI32,
    DsOp::MinRtnU32,
    DsOp::MaxRtnU32,
];

fn encode_lane_address(word: u32, lane: usize) -> u32 {
    (word & !0x007c_0000) | (((lane as u32) & 31) << 18)
}

fn signed_cmp_key(word: u32) -> u32 {
    word ^ 0x8000_0000
}

fn is_better(op: DsOp, candidate: u32, current: u32) -> bool {
    if op.is_signed() {
        let c = signed_cmp_key(candidate);
        let k = signed_cmp_key(current);
        if op.is_min() { c < k } else { c > k }
    } else if op.is_min() {
        candidate < current
    } else {
        candidate > current
    }
}

fn apply_op(op: DsOp, current: u32, operand: u32) -> u32 {
    if is_better(op, operand, current) {
        operand
    } else {
        current
    }
}

fn packed_operand(op: DsOp, pattern: usize, lane: usize, size: usize) -> u32 {
    let base = operand_for_pattern(op, pattern, lane, size);
    encode_lane_address(base, lane)
}

fn encoded_input(op: DsOp, pattern: usize, size: usize) -> Vec<u32> {
    (0..size)
        .map(|lane| packed_operand(op, pattern, lane, size))
        .collect()
}

fn pattern_sign_boundary(op: DsOp, lane: usize, size: usize) -> u32 {
    let base = match op {
        DsOp::MinI32 | DsOp::MinRtnI32 => [
            0x7fff_ffffu32,
            0x0000_0001,
            0xffff_fffe,
            0x8000_0001,
            0x7fff_fffe,
            0x0000_0000,
            0x8000_0000,
            0x0000_00ff,
        ],
        DsOp::MaxI32 | DsOp::MaxRtnI32 => [
            0x8000_0000u32,
            0xffff_fffe,
            0x0000_0001,
            0x7fff_fffe,
            0x8000_0001,
            0x0000_0000,
            0x7fff_ffff,
            0xffff_ff00,
        ],
        DsOp::MinU32 | DsOp::MinRtnU32 => [
            0xffff_ffffu32,
            0x8000_0000,
            0x7fff_ffff,
            0x0000_0001,
            0xffff_fffe,
            0x0000_0100,
            0x0000_0000,
            0x1234_5678,
        ],
        DsOp::MaxU32 | DsOp::MaxRtnU32 => [
            0x0000_0000u32,
            0x0000_0001,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_fffe,
            0x00ff_0000,
            0xffff_ffff,
            0x8765_4321,
        ],
    };
    let mut v = base[lane % base.len()] ^ ((lane as u32).wrapping_mul(0x9e37_79b9) >> 1);
    if op.is_signed() && lane.is_multiple_of(17) {
        v ^= 0x8000_0000;
    }
    if size > 64 && lane == size / 2 {
        v = match op {
            DsOp::MinI32 | DsOp::MinRtnI32 => 0x8000_0002,
            DsOp::MaxI32 | DsOp::MaxRtnI32 => 0x7fff_fffd,
            DsOp::MinU32 | DsOp::MinRtnU32 => 0x0000_0002,
            DsOp::MaxU32 | DsOp::MaxRtnU32 => 0xffff_fffd,
        };
    }
    v
}

fn pattern_sparse_winner(op: DsOp, lane: usize, size: usize) -> u32 {
    let winner_lane = (size / 3).min(size.saturating_sub(1));
    let winner = match op {
        DsOp::MinI32 | DsOp::MinRtnI32 => 0x8000_0000,
        DsOp::MaxI32 | DsOp::MaxRtnI32 => 0x7fff_ffff,
        DsOp::MinU32 | DsOp::MinRtnU32 => 0x0000_0000,
        DsOp::MaxU32 | DsOp::MaxRtnU32 => 0xffff_ffff,
    };
    let filler = match op {
        DsOp::MinI32 | DsOp::MinRtnI32 => 0x7fff_ff00u32.wrapping_sub((lane % 127) as u32),
        DsOp::MaxI32 | DsOp::MaxRtnI32 => 0x8000_0100u32.wrapping_add((lane % 127) as u32),
        DsOp::MinU32 | DsOp::MinRtnU32 => 0xffff_ff00u32.wrapping_sub((lane % 127) as u32),
        DsOp::MaxU32 | DsOp::MaxRtnU32 => 0x0000_0100u32.wrapping_add((lane % 127) as u32),
    };
    if lane == winner_lane { winner } else { filler }
}

fn pattern_dense(lane: usize) -> u32 {
    (lane as u32)
        .wrapping_mul(0x9e37_79b9)
        .wrapping_add(0x85eb_ca6b)
}

fn pattern_equality_identity(op: DsOp, lane: usize, size: usize) -> u32 {
    let identity = op.identity();
    let winner = match op {
        DsOp::MinI32 | DsOp::MinRtnI32 => 0x8000_0005,
        DsOp::MaxI32 | DsOp::MaxRtnI32 => 0x7fff_fffa,
        DsOp::MinU32 | DsOp::MinRtnU32 => 0x0000_0005,
        DsOp::MaxU32 | DsOp::MaxRtnU32 => 0xffff_fffa,
    };
    if size <= 4 {
        if lane == 0 { winner } else { identity }
    } else {
        match lane % 4 {
            0 => identity,
            1 => winner,
            2 => winner,
            _ => identity,
        }
    }
}

fn operand_for_pattern(op: DsOp, pattern: usize, lane: usize, size: usize) -> u32 {
    match pattern {
        0 => pattern_sign_boundary(op, lane, size),
        1 => pattern_sparse_winner(op, lane, size),
        2 => pattern_dense(lane),
        3 => pattern_equality_identity(op, lane, size),
        _ => unreachable!("unknown pattern {pattern}"),
    }
}

fn golden(op: DsOp, input: &[u32]) -> Vec<u32> {
    if op.is_returning() {
        // Each lane operates on a distinct LDS word, initialized to the same value.
        const INITIAL: u32 = 0x8000_0001;
        input
            .iter()
            .map(|&word| INITIAL ^ apply_op(op, INITIAL, word))
            .collect()
    } else {
        input
            .chunks(32)
            .flat_map(|wave| {
                let word = wave
                    .iter()
                    .copied()
                    .fold(op.identity(), |a, b| apply_op(op, a, b));
                std::iter::repeat_n(word, wave.len())
            })
            .collect()
    }
}

#[test]
fn minmax_matches_both_cpu_interpreters() {
    for op in ALL_OPS {
        for pattern in 0..4 {
            for size in TEST_SIZES {
                let input = encoded_input(op, pattern, size);
                let expected = golden(op, &input);
                assert_eq!(
                    xenora_ref::execute(op.code(), &input).unwrap(),
                    expected,
                    "{} pattern={pattern} size={size}",
                    op.label()
                );
                assert_eq!(
                    independent_ref::execute(op.code(), &input).unwrap(),
                    expected,
                    "{} pattern={pattern} size={size}",
                    op.label()
                );
            }
        }
    }
}

#[test]
#[ignore = "requires native Metal validation"]
fn minmax_matches_native_metal() {
    let metal = xenora_metal::NativeCompute::new().expect("native Metal");
    let mut launches = 0;
    let mut words = 0;
    for op in ALL_OPS {
        let compiled = compile(Architecture::Gfx1030, op.code())
            .unwrap_or_else(|error| panic!("{}: {error}", op.label()));
        for pattern in 0..4 {
            for size in TEST_SIZES {
                let input = encoded_input(op, pattern, size);
                let expected = golden(op, &input);
                let actual = metal.run_words(&compiled.msl, ENTRY_POINT, &input).unwrap();
                assert_eq!(
                    actual,
                    expected,
                    "{} pattern={pattern} size={size}",
                    op.label()
                );
                launches += 1;
                words += actual.len();
            }
        }
    }
    println!("{launches} translated min/max shader launches, {words} words compared");
}

#[test]
fn returning_min_rejects_malformed_wait_and_unproven_addresses() {
    let good = DS_MIN_RTN_I32_COPY;
    let at = good
        .as_chunks::<4>()
        .0
        .iter()
        .position(|word| {
            let word = u32::from_le_bytes(*word);
            word >> 26 == 0x36 && (word >> 18) & 0xff == 37
        })
        .unwrap()
        * 4;
    let input = encoded_input(DsOp::MinRtnI32, 0, 32);
    let reject_each_path = |code: &[u8]| {
        assert!(compile(Architecture::Gfx1030, code).is_err());
        assert!(xenora_ref::execute(code, &input).is_err());
        assert!(independent_ref::execute(code, &input).is_err());
    };
    for (field, value) in [
        (2, good[at + 2] | 2),
        (2, good[at + 2] | 1),
        (6, 1),
        (7, 0),
        (0, 1),
    ] {
        let mut malformed = good.to_vec();
        malformed[at + field] = value;
        reject_each_path(&malformed);
    }
    let mut missing_wait = good.to_vec();
    missing_wait.drain(at + 8..at + 12);
    reject_each_path(&missing_wait);

    let mut outside = good.to_vec();
    outside[at..at + 2].copy_from_slice(&1024_u16.to_le_bytes());
    assert!(compile(Architecture::Gfx1030, &outside).is_err());
    let expected = vec![0x8000_0001; input.len()];
    assert_eq!(xenora_ref::execute(&outside, &input).unwrap(), expected);
    assert_eq!(
        independent_ref::execute(&outside, &input).unwrap(),
        expected
    );
}
