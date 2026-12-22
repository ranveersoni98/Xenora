// SPDX-License-Identifier: GPL-3.0-or-later

//! Independent CPU execution of the synthetic gfx1030 fixture subset, reference sampling, and host-side references for depth-tested rendering, indexed draws and blending.

pub mod blend;
pub mod depth;
pub mod indexed;
pub mod memory_model;
pub mod texture_sampling;

use std::fmt;

include!("parts/types.rs");

include!("parts/operand_types.rs");

include!("parts/vector_float.rs");

include!("parts/execution.rs");

include!("parts/decode.rs");

include!("parts/execution_helpers.rs");

include!("parts/proof.rs");

include!("parts/execute_wave.rs");

include!("parts/scalar.rs");

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../../fixtures/rdna2/add.bin");

    #[test]
    fn computes_the_independent_known_answers() {
        let input = [0, 1, u32::MAX, 0u32.wrapping_sub(0x1234_5678)];
        let expected = [0x1234_5678, 0x1234_5679, 0x1234_5677, 0];
        assert_eq!(execute(FIXTURE, &input), Ok(expected.to_vec()));
    }

    #[test]
    fn readfirstlane_writes_an_sgpr_with_the_lane_zero_value() {
        // buffer_load_dword v1, v0, s[0:3], 0; s_waitcnt lgkmcnt(0);
        // v_readfirstlane_b32 s9, v1 (VOP1 opcode 2; the destination field
        // bits 17-24 are an SGPR index); v_mov_b32 v2, s9;
        // buffer_store_dword v0, v2, s[0:3], 0; s_endpgm.
        let code = [
            0xe030_2000,
            0x8000_0100,
            0xbf8c_3f70,
            0x7e12_0501,
            0x7e04_0209,
            0xe070_2000,
            0x8001_0200,
            0xbbfd_0000,
            0xbf81_0000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
        // Every lane stores lane 0's loaded input, read back through the SGPR.
        assert_eq!(
            execute(&code, &[0x1111_2222, 0x3333_4444, 0x5555_6666]),
            Ok(vec![0x1111_2222; 3])
        );
        // The same-numbered VGPR is not written: reading v9 fails instead.
        let mut vgpr_read = code.clone();
        vgpr_read[16..20].copy_from_slice(&0x7e04_0309u32.to_le_bytes()); // v_mov_b32 v2, v9
        assert!(execute(&vgpr_read, &[1, 2]).is_err());
    }

    #[test]
    fn executes_both_scalar_branch_outcomes() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let inputs = [0, u32::MAX, 0x1234_5678];
        assert_eq!(
            execute(fixture, &inputs),
            Ok(vec![0x1234_5678, 0x12cb_5687, 0x1200_5600])
        );
        let mut equal = *fixture;
        equal[17] = 0x87; // Compare s8 with 7, so the SCC-zero edge is not taken.
        assert_eq!(execute(&equal, &inputs), Ok(vec![0; 3]));
    }

    #[test]
    fn rejects_invalid_branch_even_when_not_taken() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let mut invalid = *fixture;
        invalid[17] = 0x87;
        invalid[20] = 3; // Target byte 36, the VOP1 literal.
        assert_eq!(
            execute(&invalid, &[0]).unwrap_err().detail,
            "branch target is not an instruction boundary"
        );
    }

    #[test]
    fn rejects_a_non_terminating_backward_loop() {
        let code = [0xbf82_ffff_u32, 0xbf81_0000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            execute(&code, &[0]).unwrap_err().detail,
            "loop does not terminate within the execution budget"
        );
    }

    #[test]
    fn accepts_untaken_backward_branch() {
        let fixture = include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin");
        let mut equal = *fixture;
        equal[17] = 0x87; // SCC set, so the backward s_cbranch_scc0 is not taken.
        equal[20..22].copy_from_slice(&(-1i16).to_le_bytes());
        assert_eq!(execute(&equal, &[0, 1]), Ok(vec![0, 0]));
    }

    #[test]
    fn executes_exact_float_fixture_and_rejects_subnormal_operand() {
        let fixture = include_bytes!("../../../fixtures/rdna2/float-exact.bin");
        assert_eq!(
            execute(fixture, &[0, u32::MAX]),
            Ok(vec![0x410c_0000, 0x4120_0000])
        );
        let mut broken = *fixture;
        broken[36..40].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            execute(&broken, &[0]).unwrap_err().detail,
            "binary32 operand or result outside domain"
        );
    }

    #[test]
    fn rejects_truncated_programs_and_trailing_bytes() {
        for length in 0..FIXTURE.len() {
            assert!(
                execute(&FIXTURE[..length], &[0]).is_err(),
                "length {length}"
            );
        }
        let mut trailing = FIXTURE.to_vec();
        trailing.push(0);
        assert_eq!(execute(&trailing, &[0]).unwrap_err().offset, FIXTURE.len());
    }

    #[test]
    fn rejects_access_before_wait() {
        let mut no_read_wait = FIXTURE.to_vec();
        no_read_wait.drain(8..12);
        assert_eq!(
            execute(&no_read_wait, &[1]).unwrap_err().detail,
            "VGPR read before load wait"
        );
        let mut no_write_wait = FIXTURE.to_vec();
        no_write_wait.drain(36..40);
        assert_eq!(
            execute(&no_write_wait, &[1]).unwrap_err().detail,
            "outstanding transfer at termination"
        );
    }

    #[test]
    fn decodes_high_register_indices() {
        // V_MOV_B32 v255, v254 and V_ADD_NC_U32 v255, v128, v255.
        let code = [
            0xfe, 0x03, 0xfe, 0x7f, 0xff, 0, 0x25, 0xd5, 0x80, 0xff, 0x03, 0x02, 0, 0, 0x81, 0xbf,
        ];
        assert_eq!(
            decode(&code),
            Ok(vec![
                DecodedInstruction {
                    offset: 0,
                    byte_len: 4,
                    op: Op::Move(255, Source::Register(254))
                },
                DecodedInstruction {
                    offset: 4,
                    byte_len: 8,
                    op: Op::Add(255, 128, 255)
                },
                DecodedInstruction {
                    offset: 12,
                    byte_len: 4,
                    op: Op::End
                },
            ])
        );
    }

    #[test]
    fn vop3_unused_src2_zero_selector_matches_inline_zero() {
        // VOP3A word pair: encoding in bits 31:26, opcode in bits 25:16,
        // VDST in bits 7:0, and the three 9-bit selectors in the second word.
        // The decoder admits the zero selector (0) beside inline zero (128)
        // for the unused SRC2 of these two-source forms; execution reads only
        // SRC0/SRC1, so both encodings must decode identically.
        fn vop3a(opcode: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> Vec<u8> {
            let first = 0xd400_0000 | opcode << 16 | dst;
            let second = src0 | src1 << 9 | src2 << 18;
            [first, second]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect()
        }
        fn vop3p(op: u32, dst: u32, src0: u32, src1: u32, src2: u32) -> Vec<u8> {
            let first = 0xcc00_0000 | op << 16 | dst;
            let second = src0 | src1 << 9 | src2 << 18 | 3 << 27;
            [first, second]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect()
        }
        // (opcode, dst, SRC0, SRC1): a generic VOP3A integer shift, a generic
        // float, the legacy multiply, and the three binary16 forms, each with
        // VGPR sources.
        for (opcode, dst, src0, src1) in [
            (282, 2, 256, 257),
            (259, 2, 256, 257),
            (263, 2, 256, 257),
            (306, 2, 256, 257),
            (785, 2, 256, 257),
            (315, 2, 256, 257),
        ] {
            let inline_zero = decode(&vop3a(opcode, dst, src0, src1, 128));
            assert!(
                inline_zero.is_ok(),
                "opcode {opcode} with SRC2 inline zero must decode"
            );
            assert_eq!(
                decode(&vop3a(opcode, dst, src0, src1, 0)),
                decode(&vop3a(opcode, dst, src0, src1, 128)),
                "opcode {opcode} with SRC2 zero"
            );
            assert!(
                decode(&vop3a(opcode, dst, src0, src1, 129)).is_err(),
                "opcode {opcode} with SRC2 129 must be refused"
            );
        }
        // Compares keep the documented inline-zero SRC2 requirement: the zero
        // selector is not an alias for them (docs/shaders/vector-compare.md
        // section 11).
        assert!(decode(&vop3a(128, 106, 256, 257, 128)).is_ok());
        assert!(decode(&vop3a(128, 106, 256, 257, 0)).is_err());
        // VOP3 unary: SRC1 and SRC2 are both unused and each may be 0 or 128.
        assert!(decode(&vop3a(389, 2, 256, 128, 128)).is_ok());
        for (src1, src2) in [(0, 128), (128, 0), (0, 0)] {
            assert_eq!(
                decode(&vop3a(389, 2, 256, src1, src2)),
                decode(&vop3a(389, 2, 256, 128, 128)),
                "unary SRC1 {src1} SRC2 {src2}"
            );
        }
        // VOP3P two-source form (opcode 2): unused SRC2 may be 0 or 128.
        assert!(decode(&vop3p(2, 2, 256, 257, 128)).is_ok());
        assert_eq!(
            decode(&vop3p(2, 2, 256, 257, 0)),
            decode(&vop3p(2, 2, 256, 257, 128))
        );
        assert!(decode(&vop3p(2, 2, 256, 257, 1)).is_err());
        // Used SRC2 stays strict: conditional select (257) and the carry
        // forms (296) require SRC2 == vcc_lo (106), not the unused zero forms.
        assert!(decode(&vop3a(257, 2, 256, 257, 0)).is_err());
        assert!(decode(&vop3a(257, 2, 256, 257, 128)).is_err());
        assert!(decode(&vop3a(296, 2, 256, 257, 0)).is_err());
        assert!(decode(&vop3a(296, 2, 256, 257, 128)).is_err());
    }

    const IMAGE_SAMPLE_LZ_FIXTURE: &[u8] =
        include_bytes!("../../../fixtures/rdna2/image-sample-lz-dmask1.bin");
    const IMAGE_SAMPLE_L_LOD1_FIXTURE: &[u8] =
        include_bytes!("../../../fixtures/rdna2/image-sample-l-lod1.bin");

    /// The 20 per-lane (u, v) cases. Every value has a zero low 16-bit half so
    /// the fixture can pack both into one word (see `packed`).
    const IMAGE_SAMPLE_CASES: [(f32, f32); 20] = [
        (0.125, 0.125), // mip 0 texel (0, 0) centre
        (0.375, 0.125), // texel (1, 0)
        (0.625, 0.125), // texel (2, 0)
        (0.875, 0.125), // texel (3, 0)
        (0.125, 0.375), // texel (0, 1)
        (0.125, 0.625), // texel (0, 2)
        (0.125, 0.875), // texel (0, 3)
        (0.875, 0.875), // texel (3, 3)
        (0.25, 0.25),   // exactly on the edge: 0.25 * 4 = 1.0
        (0.5, 0.5),     // exactly on the edge: 0.5 * 4 = 2.0
        (-0.5, 0.125),  // u < 0 clamps to x = 0
        (1.5, 0.125),   // u > 1 clamps to x = 3
        (0.125, 1.5),   // v > 1 clamps to y = 3
        (-0.5, -0.5),   // both clamp to the first texel
        (1.5, 1.5),     // both clamp to the last texel
        (0.0, 0.0),     // first texel
        (1.0, 1.0),     // last texel
        (0.75, 0.25),   // texel (3, 1)
        (0.25, 0.75),   // texel (1, 3)
        (0.5, 0.25),    // texel (2, 1)
    ];

    fn packed(u: f32, v: f32) -> u32 {
        (u.to_bits() >> 16) | (v.to_bits() & 0xffff_0000)
    }

    /// Texel byte `(level << 6) | (y << 4) | (x << 2) | channel` makes every
    /// channel of every texel distinct.
    fn texel_byte(level: u32, x: usize, y: usize, channel: usize) -> u8 {
        ((level << 6) | ((y as u32) << 4) | ((x as u32) << 2) | channel as u32) as u8
    }

    /// The 4x4 mip 0 followed by the 2x2 mip 1, packed as little-endian words.
    fn image_sample_texels() -> Vec<u32> {
        let mut bytes = Vec::new();
        for level in 0..2u32 {
            let extent = 4usize >> level;
            for y in 0..extent {
                for x in 0..extent {
                    for channel in 0..4 {
                        bytes.push(texel_byte(level, x, y, channel));
                    }
                }
            }
        }
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect()
    }

    /// The synthetic input: a 4x4 RGBA8 unorm T# with two levels (base field 1
    /// = byte offset 0x100), an S# with point mip filtering and a 1.0 maximum
    /// LOD, the 20 packed coordinate cases at words 12..32, and the texels at
    /// word 64.
    fn image_sample_input() -> Vec<u32> {
        let mut input = vec![
            0x0000_0001, // T# base-address field 1 -> byte offset 0x100
            0xC380_0000, // min lod 0, format 56, width-1 3 high bits
            0x8000_C000, // width-1 3 low bits, height-1 3, resource level 1
            0x9001_0fac, // dst_sel RGBA, base 0, last 1, type 9 (2D)
            0,
            0,
            0,
            0,           // 256-bit extension words (zero for a 2D texture)
            0x0000_0092, // S# clamp_x/y/z = ClampLastTexel (2)
            0x0010_0000, // S# max lod 0x100 = 1.0 (4.8 fixed point)
            0x0400_0000, // S# mip filter point (1) at 91:90
            0,
        ];
        input.extend(IMAGE_SAMPLE_CASES.map(|(u, v)| packed(u, v)));
        input.resize(64, 0);
        input.extend(image_sample_texels());
        input
    }

    fn texel_index(u: f32, v: f32, mip: u32) -> (usize, usize) {
        let extent = 4usize >> mip;
        let x = ((u.clamp(0.0, 1.0) * extent as f32).floor() as usize).min(extent - 1);
        let y = ((v.clamp(0.0, 1.0) * extent as f32).floor() as usize).min(extent - 1);
        (x, y)
    }

    /// One output word per dispatch index. Every lane loads its packed coordinate
    /// word `input[lane]`, splits it into u (low half shifted into the float's
    /// high half) and v (high half), and samples `component` of the mip.
    fn image_sample_expected(input: &[u32], mip: u32, component: usize) -> Vec<u32> {
        input
            .iter()
            .map(|&word| {
                let u = f32::from_bits((word & 0xffff) << 16);
                let v = f32::from_bits(word & 0xffff_0000);
                let (x, y) = texel_index(u, v, mip);
                (f32::from(texel_byte(mip, x, y, component)) / 255.0).to_bits()
            })
            .collect()
    }

    #[test]
    fn decodes_and_executes_image_sample_lz() {
        let program = decode(IMAGE_SAMPLE_LZ_FIXTURE).expect("decode image-sample fixture");
        assert!(program.iter().any(|instruction| matches!(
            instruction.op,
            Op::ImageSample {
                explicit_lod: false,
                ..
            }
        )));
        let input = image_sample_input();
        let output = execute(IMAGE_SAMPLE_LZ_FIXTURE, &input).expect("execute");
        assert_eq!(output, image_sample_expected(&input, 0, 0));
        // The selected red channel differs across the grid; the test would not
        // pass with a single texel or a dropped coordinate.
        assert!(output.windows(2).any(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn decodes_and_executes_image_sample_l_at_lod_one() {
        let program = decode(IMAGE_SAMPLE_L_LOD1_FIXTURE).expect("decode image-sample_l fixture");
        assert!(program.iter().any(|instruction| matches!(
            instruction.op,
            Op::ImageSample {
                explicit_lod: true,
                ..
            }
        )));
        let input = image_sample_input();
        let output = execute(IMAGE_SAMPLE_L_LOD1_FIXTURE, &input).expect("execute");
        assert_eq!(output, image_sample_expected(&input, 1, 0));
        assert_ne!(output, image_sample_expected(&input, 0, 0));
    }

    /// The image-sample program with a partial EXEC mask: the masked lanes
    /// sample and the rest keep the value their destination already held.
    /// The words match the assembled fixture, with `s_mov_b32 exec_lo, mask`
    /// between the destination initialisation and the sample.
    fn image_sample_program(mask: u32) -> Vec<u8> {
        let mut words: Vec<u32> = (0..12).map(|index| 0xbe88_0380 + (index << 16)).collect();
        words.extend([
            0xf428_0200,
            0xfa00_0000, // s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0
            0xf428_0300,
            0xfa00_0010, // s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10
            0xf428_0400,
            0xfa00_0020, // s_buffer_load_dwordx4 s[16:19], s[0:3], 0x20
            0xbf8c_c07f, // s_waitcnt lgkmcnt(0)
            0xe030_2000,
            0x8000_0100, // buffer_load_dword v1, v0, s[0:3], 0 idxen
            0xbf8c_3f70, // s_waitcnt vmcnt(0)
            0x7e16_0290, // v_mov_b32_e32 v11, 16
            0x3404_030b, // v_lshlrev_b32_e32 v2, v11, v1
            0x7e14_02ff,
            0xffff_0000,        // v_mov_b32_e32 v10, 0xffff0000
            0x3606_030a,        // v_and_b32_e32 v3, v10, v1
            0x7e0a_0290,        // v_mov_b32_e32 v5, 16: the prior destination value
            0xbefe_0380 | mask, // s_mov_b32 exec_lo, mask
            0xf09c_0108,
            0x0082_0502, // image_sample_lz v5, v[2:3], s[8:15], s[16:19] dmask:0x1
            0xbefe_03c1, // s_mov_b32 exec_lo, -1: the store needs a full wave
            0xe070_2000,
            0x8001_0500, // buffer_store_dword v5, v0, s[4:7], 0 idxen
            0xbbfd_0000, // s_waitcnt_vscnt null, 0
            0xbf81_0000, // s_endpgm
        ]);
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// An inactive lane keeps the value its destination already held: the
    /// sample writes only the lanes the EXEC mask selects.
    #[test]
    fn image_sample_keeps_the_prior_destination_in_inactive_lanes() {
        let input = image_sample_input();
        let sampled = image_sample_expected(&input, 0, 0);
        // Lanes 0 and 2 of every wave sample; the rest keep the sixteen the
        // destination was initialised with.
        let expected: Vec<u32> = sampled
            .iter()
            .enumerate()
            .map(|(index, value)| match index % 32 {
                0 | 2 => *value,
                _ => 16,
            })
            .collect();
        let output = execute(&image_sample_program(0b101), &input).expect("execute");
        assert_eq!(output, expected);
        // An active lane holds the sample and an inactive one its prior value.
        assert_eq!(output[0], sampled[0]);
        assert_eq!(output[1], 16);
        assert_eq!(output[3], 16);
    }

    #[test]
    fn image_sample_lz_rejects_invalid_descriptors() {
        let rejects = |input: Vec<u32>, detail: &str| {
            assert_eq!(
                execute(IMAGE_SAMPLE_LZ_FIXTURE, &input).unwrap_err().detail,
                detail
            );
        };
        // A nonzero 256-bit extension word is refused.
        let mut input = image_sample_input();
        input[4] = 1;
        rejects(input, "nonzero 256-bit resource extension words");
        // A sampler that is not point-and-clamp is refused.
        let mut input = image_sample_input();
        input[8] = 0; // clamp_x = Wrap (0), not ClampLastTexel (2)
        rejects(
            input,
            "sampler addressing is not clamp-to-last-texel with normalized coordinates",
        );
        // A resource of the wrong type is refused.
        let mut input = image_sample_input();
        input[3] = 0x8000_0fac; // type 8 (1D), not 9 (2D)
        rejects(input, "resource descriptor is not a 2D image");
        // Reserved width and height bits are refused.
        let mut input = image_sample_input();
        input[2] |= 1 << 12;
        rejects(input, "resource width or height sets a reserved high bit");
        // A swizzled resource is refused.
        let mut input = image_sample_input();
        input[3] |= 1 << 20;
        rejects(input, "resource swizzle mode is not linear");
        // A nonzero resource minimum LOD is refused.
        let mut input = image_sample_input();
        input[1] |= 1 << 8;
        rejects(input, "resource minimum LOD is nonzero");
        // A last level below the base level is refused.
        let mut input = image_sample_input();
        input[3] = (input[3] & !(0xf << 16)) | (1 << 12);
        rejects(input, "resource last level is below base level");
        // A mip filter of none is refused.
        let mut input = image_sample_input();
        input[10] = 0;
        rejects(input, "sampler mip filtering is not point");
        // A nonzero z filter, a mismatched clamp z, a LOD bias, a nonzero
        // minimum LOD and a maximum LOD below the last level are all refused.
        let mut input = image_sample_input();
        input[10] |= 1 << 24;
        rejects(input, "sampler filtering is not point");
        let mut input = image_sample_input();
        input[8] = 0x12;
        rejects(
            input,
            "sampler addressing is not clamp-to-last-texel with normalized coordinates",
        );
        let mut input = image_sample_input();
        input[10] |= 1;
        rejects(input, "sampler sets bits the validator does not support");
        let mut input = image_sample_input();
        input[9] = 1;
        rejects(
            input,
            "sampler LOD range does not cover the resource mip levels",
        );
        let mut input = image_sample_input();
        input[9] = 0;
        rejects(
            input,
            "sampler LOD range does not cover the resource mip levels",
        );
    }
}
