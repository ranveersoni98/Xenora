// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_decoder::{
    Architecture, DecodeError, DecodeErrorKind, DecodedInstruction, ExportTarget, Instruction,
    InterpolationPhase, decode,
};

#[test]
fn decodes_export_registers_and_interpolation_fields_in_byte_order() {
    // Derived with llvm-mc -triple=amdgcn -mcpu=gfx1030 -show-encoding:
    // exp param0, v255, v128, v15, v1
    // v_interp_p1_f32 v255, v254, attr31.z
    // v_interp_p2_f32 v128, v255, attr1.w
    let bytes = [
        0x0f, 0x02, 0x00, 0xf8, 0xff, 0x80, 0x0f, 0x01, 0xfe, 0x7e, 0xfc, 0xcb, 0xff, 0x07, 0x01,
        0xca,
    ];
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        [
            DecodedInstruction {
                offset: 0,
                byte_len: 8,
                instruction: Instruction::Export {
                    target: ExportTarget::Parameter(0),
                    sources: [255, 128, 15, 1],
                },
            },
            DecodedInstruction {
                offset: 8,
                byte_len: 4,
                instruction: Instruction::Interpolate {
                    phase: InterpolationPhase::First,
                    dst: 255,
                    coordinate: 254,
                    attribute: 31,
                    component: 2,
                },
            },
            DecodedInstruction {
                offset: 12,
                byte_len: 4,
                instruction: Instruction::Interpolate {
                    phase: InterpolationPhase::Second,
                    dst: 128,
                    coordinate: 255,
                    attribute: 1,
                    component: 3,
                },
            },
        ],
    );
}

#[test]
fn rejects_truncated_export_and_each_invalid_operand_field() {
    let valid = 0xf800_180fu32;
    let bytes = valid.to_le_bytes();
    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap_err(),
        DecodeError {
            offset: 0,
            kind: DecodeErrorKind::Truncated {
                needed: 8,
                available: 4
            },
        },
    );
    // Bits 4-6 select another color target and bit 7 selects MRTZ.
    // Bit 10 enables compression and bit 11 clears DONE.
    for bit in (0..26).filter(|bit| ![4, 5, 6, 7, 10, 11].contains(bit)) {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&(valid ^ (1 << bit)).to_le_bytes());
        assert!(
            matches!(
                decode(Architecture::Gfx1030, &bytes),
                Err(DecodeError {
                    offset: 0,
                    kind: DecodeErrorKind::UnsupportedForm {
                        mnemonic: "exp",
                        ..
                    },
                }),
            ),
            "export bit {bit}"
        );
    }
}

#[test]
fn phoenix_v36_compressed_export_regression() {
    let words = [0xf8001c0fu32, 0x00000100];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();

    assert_eq!(
        decode(Architecture::Gfx1030, &bytes).unwrap(),
        vec![DecodedInstruction {
            offset: 0,
            byte_len: 8,
            instruction: Instruction::NativeCompressedExport {
                target: 0,
                sources: [0, 1],
                done: true,
                valid_mask: true,
            },
        }]
    );
}

#[test]
fn high_color_exports_preserve_target_sources_and_done() {
    // llvm-mc -triple=amdgcn -mcpu=gfx1030 -show-encoding
    for (index, done, full, packed) in [
        (4, false, 0xf800_104fu32, 0xf800_144fu32),
        (7, true, 0xf800_187f, 0xf800_1c7f),
    ] {
        let bytes = [full.to_le_bytes(), [1, 2, 3, 4]].concat();
        assert_eq!(
            decode(Architecture::Gfx1030, &bytes).unwrap()[0].instruction,
            Instruction::Export {
                target: ExportTarget::RenderTarget { index, done },
                sources: [1, 2, 3, 4],
            }
        );
        let bytes = [packed.to_le_bytes(), [5, 6, 0, 0]].concat();
        assert_eq!(
            decode(Architecture::Gfx1030, &bytes).unwrap()[0].instruction,
            Instruction::NativeCompressedExport {
                target: index,
                sources: [5, 6],
                done,
                valid_mask: true,
            }
        );
    }
}

#[test]
fn compressed_color_rejects_missing_vm_depth_reserved_bits_and_extra_sources() {
    for (word, sources) in [
        (0xf800_0c7fu32, [5, 6, 0, 0]),
        (0xf800_1c8f, [5, 6, 0, 0]),
        (0xf800_3c7f, [5, 6, 0, 0]),
        (0xf800_1c7f, [5, 6, 1, 0]),
    ] {
        let bytes = [word.to_le_bytes(), sources].concat();
        assert!(matches!(
            decode(Architecture::Gfx1030, &bytes),
            Err(DecodeError {
                kind: DecodeErrorKind::UnsupportedForm {
                    mnemonic: "exp",
                    ..
                },
                ..
            })
        ));
    }
}
