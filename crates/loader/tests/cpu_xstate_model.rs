// SPDX-License-Identifier: GPL-3.0-or-later

// Independently derived from Intel SDM Vol. 1 §§8.1.8, 13.4–13.8,
// Vol. 2 FXSAVE/FXRSTOR/FINIT/FNINIT, and Vol. 3A §15.2 Table 15-2.
// These tests describe the synthetic architectural model, not an x86 hardware run.
use xenora_loader::cpu::Mxcsr;
use xenora_loader::cpu::xstate::{ExtendedState, PointerFormat, XstateError};

// Physical R0–R7. Includes positive zero, a denormal, infinity, an
// unsupported encoding (nonzero exponent without the integer bit), and
// deliberately nonzero payloads marked empty.
const PHYSICAL: [[u8; 10]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 128, 255, 63],
    [11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
    [0; 10],
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 128, 255, 127],
    [21, 22, 23, 24, 25, 26, 27, 28, 29, 30],
    [0, 0, 0, 0, 0, 0, 0, 192, 0, 192],
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 0],
];
const TOP_THREE_ORDER: [usize; 8] = [3, 4, 5, 6, 7, 0, 1, 2];
const XMM_FIRST: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
const XMM_LAST: u128 = 0x80ff_7e6d_5c4b_3a29_1807_f6e5_d4c3_b2a1;
const YMM_FIRST: u128 = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00;
const YMM_LAST: u128 = 0x8877_6655_4433_2211_00ff_eedd_ccbb_aa99;

fn sample() -> ExtendedState {
    let mut state = ExtendedState::default();
    state.x87.control = 0x077f;
    state.x87.status = 0x5a00; // TOP=3, C3 and C1 set.
    state.x87.tag = 0x8e9c; // R0 valid, R2 zero, R3/R4/R7 special, R6 valid.
    state.st = PHYSICAL;
    state.fip = 0x1122_3344_5566_7788;
    state.fdp = 0x99aa_bbcc_ddee_ff00;
    state.fop = 0x0532;
    state.fcs = 0x1234;
    state.fds = 0x5678;
    state.mxcsr = Mxcsr(0x3f81);
    state.xmm[0] = XMM_FIRST;
    state.xmm[15] = XMM_LAST;
    state.ymm_high[0] = YMM_FIRST;
    state.ymm_high[15] = YMM_LAST;
    state
}

fn legacy_image(format: PointerFormat) -> [u8; 512] {
    let mut bytes = [0; 512];
    bytes[0..8].copy_from_slice(&[0x7f, 0x07, 0x00, 0x5a, 0xdd, 0, 0x32, 0x05]);
    match format {
        PointerFormat::Legacy32 => {
            bytes[8..16].copy_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x34, 0x12, 0, 0]);
            bytes[16..24].copy_from_slice(&[0, 0xff, 0xee, 0xdd, 0x78, 0x56, 0, 0]);
        }
        PointerFormat::Pointer64 => {
            bytes[8..16].copy_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
            bytes[16..24].copy_from_slice(&[0, 0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99]);
        }
    }
    bytes[24..28].copy_from_slice(&[0x81, 0x3f, 0, 0]);
    bytes[28..32].copy_from_slice(&[0xff, 0xff, 0, 0]);
    for (logical, physical) in TOP_THREE_ORDER.iter().copied().enumerate() {
        let offset = 32 + logical * 16;
        bytes[offset..offset + 10].copy_from_slice(&PHYSICAL[physical]);
    }
    bytes[160..176].copy_from_slice(&XMM_FIRST.to_le_bytes());
    bytes[400..416].copy_from_slice(&XMM_LAST.to_le_bytes());
    bytes
}

#[test]
fn fxsave_layout_and_fxrstor_tags_with_nonzero_top() {
    for format in [PointerFormat::Legacy32, PointerFormat::Pointer64] {
        let state = sample();
        let mut output = [0xa5; 512];
        let reference = legacy_image(format);
        state.fxsave(0x1000, &mut output, format).unwrap();
        assert_eq!(&output[0..5], &reference[0..5]);
        assert_eq!(&output[6..8], &reference[6..8]);
        assert_eq!(&output[8..14], &reference[8..14]);
        assert_eq!(&output[16..22], &reference[16..22]);
        if matches!(format, PointerFormat::Pointer64) {
            assert_eq!(&output[14..16], &reference[14..16]);
            assert_eq!(&output[22..24], &reference[22..24]);
        }
        assert_eq!(&output[24..32], &reference[24..32]);
        for register in 0..8 {
            let offset = 32 + register * 16;
            assert_eq!(
                &output[offset..offset + 10],
                &reference[offset..offset + 10]
            );
        }
        assert_eq!(&output[160..416], &reference[160..416]);
        // Reserved bytes are not guaranteed to be preserved. The final 48
        // bytes, on the other hand, are specifically available to software.
        assert_eq!(&output[464..512], &[0xa5; 48]);
        assert_eq!(state, sample());

        let mut restored = ExtendedState {
            ymm_high: [u128::MAX; 16],
            fcs: 0xffff,
            fds: 0xffff,
            ..ExtendedState::default()
        };
        restored.fxrstor(0x1000, &reference, format).unwrap();
        assert_eq!(restored.x87.control, 0x077f);
        assert_eq!(restored.x87.status, 0x5a00);
        assert_eq!(restored.x87.tag, 0x8e9c);
        assert_eq!(restored.st, PHYSICAL);
        assert_eq!(restored.fop, 0x0532);
        assert_eq!(restored.mxcsr, Mxcsr(0x3f81));
        assert_eq!(restored.xmm, state.xmm);
        assert_eq!(restored.ymm_high, [u128::MAX; 16]);
        match format {
            PointerFormat::Legacy32 => {
                assert_eq!(restored.fip, 0x5566_7788);
                assert_eq!(restored.fdp, 0xddee_ff00);
                assert_eq!(restored.fcs, 0x1234);
                assert_eq!(restored.fds, 0x5678);
            }
            PointerFormat::Pointer64 => {
                assert_eq!(restored.fip, 0x1122_3344_5566_7788);
                assert_eq!(restored.fdp, 0x99aa_bbcc_ddee_ff00);
                assert_eq!(restored.fcs, 0);
                assert_eq!(restored.fds, 0);
            }
        }
    }
}

#[test]
fn fxsave_restore_reject_invalid_alignment_and_mxcsr_transactionally() {
    let mut state = sample();
    let original = state.clone();
    let mut output = [0x99; 512];
    assert_eq!(
        state.fxsave(0x1008, &mut output, PointerFormat::Pointer64),
        Err(XstateError::Misaligned)
    );
    assert_eq!(output, [0x99; 512]);
    let mut input = legacy_image(PointerFormat::Pointer64);
    assert_eq!(
        state.fxrstor(0x1008, &input, PointerFormat::Pointer64),
        Err(XstateError::Misaligned)
    );
    assert_eq!(state, original);
    input[0..2].copy_from_slice(&0x037f_u16.to_le_bytes());
    input[24..28].copy_from_slice(&0x8000_1f80_u32.to_le_bytes());
    // Even a mask with all bits set does not authorize a reserved MXCSR bit.
    input[28..32].fill(0xff);
    assert_eq!(
        state.fxrstor(0x1000, &input, PointerFormat::Pointer64),
        Err(XstateError::InvalidMxcsr)
    );
    assert_eq!(state, original);
}

#[test]
fn mmx_physical_alias_emms_and_fninit() {
    let mut state = sample();
    let mut expected = state.clone();
    assert_eq!(state.mmx_read(1).unwrap(), 0x1211_100f_0e0d_0c0b);
    assert_eq!(state, expected); // Inspection of the raw MMX alias.
    state.mmx_write(1, 0x0123_4567_89ab_cdef).unwrap();
    expected.st[1] = [0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01, 0xff, 0xff];
    expected.x87.status = 0x4200;
    expected.x87.tag = 0;
    assert_eq!(state, expected);
    assert_eq!(state.mmx_read(1).unwrap(), 0x0123_4567_89ab_cdef);
    assert_eq!(state.mmx_read(8), Err(XstateError::InvalidRegister));
    assert_eq!(state.mmx_write(8, 0), Err(XstateError::InvalidRegister));
    assert_eq!(state, expected);

    state.x87.status = 0x5a00;
    state.x87.tag = 0xffff;
    state.enter_mmx();
    assert_eq!(state, expected);

    state.x87.status = 0x5a00;
    state.emms();
    expected.x87.tag = 0xffff;
    assert_eq!(state, expected);

    state.fninit();
    expected.x87.control = 0x037f;
    expected.x87.status = 0;
    expected.fip = 0;
    expected.fdp = 0;
    expected.fop = 0;
    expected.fcs = 0;
    expected.fds = 0;
    assert_eq!(state, expected);
}

#[test]
fn xsave_uses_standard_offsets_and_preserves_unrequested_components() {
    let state = sample();
    let mut image = [0xa5; 832];
    image[512..520].copy_from_slice(&0x82_u64.to_le_bytes());
    // Request x87 and YMM_H, plus an unsupported feature excluded by XCR0.
    state
        .xsave(0x1000, &mut image, PointerFormat::Pointer64, 7, 0x105)
        .unwrap();
    let reference = legacy_image(PointerFormat::Pointer64);
    assert_eq!(&image[0..5], &reference[0..5]);
    assert_eq!(&image[6..32], &reference[6..32]);
    for register in 0..8 {
        let offset = 32 + register * 16;
        assert_eq!(&image[offset..offset + 10], &reference[offset..offset + 10]);
    }
    assert_eq!(&image[160..416], &[0xa5; 256]);
    assert_eq!(&image[464..512], &[0xa5; 48]);
    // Preserve both unrelated header bits and the remainder of the header.
    assert_eq!(&image[512..520], &0x87_u64.to_le_bytes());
    assert_eq!(&image[520..576], &[0xa5; 56]);
    assert_eq!(&image[576..592], &YMM_FIRST.to_le_bytes());
    assert_eq!(&image[592..816], &[0; 224]);
    assert_eq!(&image[816..832], &YMM_LAST.to_le_bytes());

    // XCR0 excludes AVX even if the instruction mask requests it.
    let mut disabled = [0x6b; 832];
    disabled[512..520].copy_from_slice(&0_u64.to_le_bytes());
    state
        .xsave(0x1000, &mut disabled, PointerFormat::Pointer64, 3, 4)
        .unwrap();
    let mut unchanged = [0x6b; 832];
    unchanged[512..520].copy_from_slice(&0_u64.to_le_bytes());
    assert_eq!(disabled, unchanged);
}

#[test]
fn xsave_sse_only_preserves_x87_and_avx_and_restore_loads_all_selected_lanes() {
    let state = sample();
    let mut image = [0x6d; 832];
    image[512..520].copy_from_slice(&4_u64.to_le_bytes());
    state
        .xsave(0x1000, &mut image, PointerFormat::Legacy32, 7, 2)
        .unwrap();
    let expected = legacy_image(PointerFormat::Legacy32);
    assert_eq!(&image[..24], &[0x6d; 24]);
    assert_eq!(&image[24..32], &expected[24..32]);
    assert_eq!(&image[32..160], &[0x6d; 128]);
    assert_eq!(&image[160..416], &expected[160..416]);
    assert_eq!(&image[464..512], &[0x6d; 48]);
    assert_eq!(&image[512..520], &6_u64.to_le_bytes());
    assert_eq!(&image[520..832], &[0x6d; 312]);

    // Separately build a valid header and image; don't restore output from
    // the shared implementation as the sole verification of serialization.
    let mut input = [0; 832];
    input[..512].copy_from_slice(&expected);
    input[512..520].copy_from_slice(&7_u64.to_le_bytes());
    input[576..592].copy_from_slice(&YMM_FIRST.to_le_bytes());
    input[816..832].copy_from_slice(&YMM_LAST.to_le_bytes());
    let mut restored = ExtendedState::default();
    restored
        .xrstor(0x1000, &input, PointerFormat::Legacy32, 7, 7)
        .unwrap();
    let mut expected_state = sample();
    expected_state.fip = 0x5566_7788;
    expected_state.fdp = 0xddee_ff00;
    assert_eq!(restored, expected_state);
}

#[test]
fn xrstor_initializes_requested_missing_components_and_loads_mxcsr() {
    let mut image = [0; 832];
    image[0..512].copy_from_slice(&legacy_image(PointerFormat::Pointer64));
    image[512..520].copy_from_slice(&1_u64.to_le_bytes());
    image[576..592].copy_from_slice(&YMM_FIRST.to_le_bytes());
    let mut state = sample();
    state.mxcsr = Mxcsr(0x1f80);
    let mut expected = state.clone();
    expected.xmm = [0; 16];
    expected.ymm_high = [0; 16];
    expected.mxcsr = Mxcsr(0x3f81);
    state
        .xrstor(0x1000, &image, PointerFormat::Pointer64, 7, 6)
        .unwrap();
    assert_eq!(state, expected);

    image[512..520].copy_from_slice(&0_u64.to_le_bytes());
    state = sample();
    expected = state.clone();
    expected.x87.control = 0x037f;
    expected.x87.status = 0;
    expected.x87.tag = 0xffff;
    expected.st = [[0; 10]; 8];
    expected.fip = 0;
    expected.fdp = 0;
    expected.fop = 0;
    expected.fcs = 0;
    expected.fds = 0;
    state
        .xrstor(0x1000, &image, PointerFormat::Pointer64, 7, 1)
        .unwrap();
    assert_eq!(state, expected);

    // Request only AVX; the standard format loads MXCSR without XMMs.
    image[512..520].copy_from_slice(&4_u64.to_le_bytes());
    image[816..832].copy_from_slice(&YMM_LAST.to_le_bytes());
    state = ExtendedState::default();
    state.xmm = [u128::MAX; 16];
    expected = state.clone();
    expected.mxcsr = Mxcsr(0x3f81);
    expected.ymm_high[0] = YMM_FIRST;
    expected.ymm_high[15] = YMM_LAST;
    state
        .xrstor(0x1000, &image, PointerFormat::Pointer64, 7, 4)
        .unwrap();
    assert_eq!(state, expected);
}

#[test]
fn xstate_faults_preserve_state_and_output() {
    let mut state = sample();
    let original = state.clone();
    let mut image = [0; 832];
    image[24..28].copy_from_slice(&0x1f80_u32.to_le_bytes());
    let unchanged = image;
    assert_eq!(
        state.xsave(0x1020, &mut image, PointerFormat::Pointer64, 7, 7),
        Err(XstateError::Misaligned)
    );
    assert_eq!(image, unchanged);
    assert_eq!(
        state.xrstor(0x1020, &image, PointerFormat::Pointer64, 7, 7),
        Err(XstateError::Misaligned)
    );
    assert_eq!(state, original);
    for invalid_xcr0 in [0, 2, 5, 0x87] {
        assert_eq!(
            state.xsave(
                0x1000,
                &mut image,
                PointerFormat::Pointer64,
                invalid_xcr0,
                7
            ),
            Err(XstateError::InvalidXcr0)
        );
        assert_eq!(image, unchanged);
        assert_eq!(
            state.xrstor(0x1000, &image, PointerFormat::Pointer64, invalid_xcr0, 7),
            Err(XstateError::InvalidXcr0)
        );
        assert_eq!(state, original);
    }
    for (offset, invalid_byte) in [(512, 8), (520, 1), (527, 0x80), (528, 1)] {
        image = unchanged;
        image[offset] = invalid_byte;
        assert_eq!(
            state.xrstor(0x1000, &image, PointerFormat::Pointer64, 7, 0),
            Err(XstateError::InvalidHeader)
        );
        assert_eq!(state, original);
    }
    image = unchanged;
    image[24..28].copy_from_slice(&0x10000_u32.to_le_bytes());
    // Missing SSE/AVX bits do not exempt the mandatory MXCSR load.
    assert_eq!(
        state.xrstor(0x1000, &image, PointerFormat::Pointer64, 7, 7),
        Err(XstateError::InvalidMxcsr)
    );
    assert_eq!(state, original);
}

#[test]
fn xsave_conservatively_marks_even_initial_selected_components_present() {
    // SDM Vol. 1 §§13.6, 13.8.3 permit an always-one XINUSE implementation.
    // In particular, restoring a present but all-zero XMM component must
    // never be followed immediately by a save claiming it is not in use.
    let mut state = ExtendedState::default();
    let mut input = [0; 832];
    input[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    for present in [0u64, 2] {
        input[512..520].copy_from_slice(&present.to_le_bytes());
        state
            .xrstor(0x1000, &input, PointerFormat::Pointer64, 7, 2)
            .unwrap();
        assert_eq!(state.xmm, [0; 16]);
        for xcr0 in [1u64, 3, 7] {
            for mask in 0..8 {
                let mut output = [0xa5; 832];
                // Preserve bits already present for unrequested components.
                output[512..520].copy_from_slice(&0x80u64.to_le_bytes());
                state
                    .xsave(0x1000, &mut output, PointerFormat::Pointer64, xcr0, mask)
                    .unwrap();
                let expected = 0x80 | (xcr0 & mask);
                assert_eq!(&output[512..520], &expected.to_le_bytes());
                assert_eq!(&output[520..576], &[0xa5; 56]);
            }
        }
    }
}
