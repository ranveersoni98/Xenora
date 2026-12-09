// SPDX-License-Identifier: GPL-3.0-or-later
//! SKYFALL V73 decoder validation: independently authored property tests over
//! the repository's public gfx1030 fixtures. These assert error/offset
//! contracts only; they do not change decoder production code (owned by the
//! Phoenix shader/ISA workstream) and do not claim execution semantics.

use xenora_decoder::{Architecture, DecodeErrorKind, decode, decode_at};

const FIXTURES: &[(&str, &[u8])] = &[
    ("add", include_bytes!("../../../fixtures/rdna2/add.bin")),
    (
        "bitwise-branch",
        include_bytes!("../../../fixtures/rdna2/bitwise-branch.bin"),
    ),
    (
        "shifts",
        include_bytes!("../../../fixtures/rdna2/shifts.bin"),
    ),
    ("or", include_bytes!("../../../fixtures/rdna2/or.bin")),
    (
        "float-exact",
        include_bytes!("../../../fixtures/rdna2/float-exact.bin"),
    ),
];

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn every_fixture_instruction_boundary_is_consistent() {
    for (name, bytes) in FIXTURES {
        let decoded = decode(Architecture::Gfx1030, bytes)
            .unwrap_or_else(|e| panic!("{name} fixture must decode: {e}"));
        assert!(!decoded.is_empty(), "{name}");
        let mut offset = 0usize;
        for instruction in &decoded {
            assert_eq!(instruction.offset, offset, "{name}: offsets must tile");
            assert!(instruction.byte_len > 0, "{name}: zero-length decode");
            assert_eq!(
                decode_at(Architecture::Gfx1030, bytes, offset).unwrap(),
                *instruction,
                "{name}: decode_at must agree with decode at {offset}"
            );
            offset += usize::from(instruction.byte_len);
        }
        assert_eq!(offset, bytes.len(), "{name}: stream fully consumed");
    }
}

#[test]
fn every_truncated_prefix_is_an_error_not_a_partial_decode() {
    for (name, bytes) in FIXTURES {
        let decoded = decode(Architecture::Gfx1030, bytes).unwrap();
        for instruction in &decoded {
            let start = instruction.offset;
            let full = &bytes[start..start + usize::from(instruction.byte_len)];
            for prefix_len in 0..full.len() {
                let error = decode_at(Architecture::Gfx1030, &full[..prefix_len], 0)
                    .expect_err(&format!("{name}@{start} prefix {prefix_len}"));
                assert_eq!(error.offset, 0);
                match error.kind {
                    DecodeErrorKind::Truncated { available, .. } => {
                        assert_eq!(available, prefix_len, "{name}@{start}");
                    }
                    other => panic!("{name}@{start} prefix {prefix_len}: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn offsets_at_and_past_the_end_are_truncated_with_zero_available() {
    let bytes = words_to_bytes(&[0xbf81_0000]); // s_end_program, from the fixture corpus
    let error = decode_at(Architecture::Gfx1030, &bytes, bytes.len()).unwrap_err();
    assert_eq!(error.offset, bytes.len());
    assert!(matches!(
        error.kind,
        DecodeErrorKind::Truncated { available: 0, .. }
    ));
    let error = decode_at(Architecture::Gfx1030, &bytes, bytes.len() + 4).unwrap_err();
    assert!(matches!(
        error.kind,
        DecodeErrorKind::Truncated { available: 0, .. }
    ));
    assert!(decode(Architecture::Gfx1030, &[]).unwrap().is_empty());
}

#[test]
fn unsupported_opcode_reports_the_exact_stream_offset() {
    let mut bytes = words_to_bytes(&[0xbf81_0000]);
    bytes.extend_from_slice(&words_to_bytes(&[0xffff_ffff]));
    let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
    assert_eq!(error.offset, 4);
    assert_eq!(
        error.kind,
        DecodeErrorKind::UnsupportedOpcode { word: 0xffff_ffff }
    );
}

#[test]
fn branch_into_a_literal_word_is_rejected_at_the_branch() {
    // s_branch forward into the literal word of the following 8-byte
    // instruction, then s_end_program (encodings from the in-repo corpus).
    let bytes = words_to_bytes(&[0xbf84_0001, 0x7e04_02ff, 0x1234_5678, 0xbf81_0000]);
    let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
    assert_eq!(error.offset, 0);
    assert!(matches!(
        error.kind,
        DecodeErrorKind::InvalidBranchTarget { .. }
    ));
}

#[test]
fn malformed_input_cannot_desynchronize_before_the_error_offset() {
    // Two valid instructions followed by one truncated byte: decode must
    // fail at offset 8, never silently reframe the stream.
    let mut bytes = words_to_bytes(&[0xbf81_0000, 0xbf81_0000]);
    bytes.push(0x7e);
    let error = decode(Architecture::Gfx1030, &bytes).unwrap_err();
    assert_eq!(error.offset, 8);
    assert!(matches!(error.kind, DecodeErrorKind::Truncated { .. }));
}
