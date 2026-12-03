// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_loader::com_wire::{
    MAX_ARRAY_BYTES, MAX_MESSAGE_BYTES, MAX_PARAMETERS, MAX_STRING_BYTES, WireCodecError,
    WireDirection, WireParameter, WireValue, decode_parameters, encode_parameters,
};

fn parameter(direction: WireDirection, value: WireValue) -> WireParameter {
    WireParameter::new(direction, value)
}

fn single_record(direction: u8, value_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    output.extend_from_slice(b"XWIR");
    output.extend_from_slice(&1u16.to_le_bytes());
    output.extend_from_slice(&[0, 0]);
    output.extend_from_slice(&1u16.to_le_bytes());
    output.extend_from_slice(&[0, 0]);
    output.push(direction);
    output.push(value_type);
    output.extend_from_slice(&[0, 0]);
    output.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    output.extend_from_slice(payload);
    output
}

#[test]
fn scalar_array_string_and_direction_round_trip() {
    let guid = [
        0x54, 0x16, 0xa9, 0x42, 0x1d, 0x91, 0xdb, 0x47, 0x86, 0x76, 0x88, 0x62, 0xec, 0x17, 0xcc,
        0x54,
    ];
    let parameters = vec![
        parameter(WireDirection::Input, WireValue::HResult(-2147024809)),
        parameter(WireDirection::InputOutput, WireValue::U32(0x7856_3412)),
        parameter(WireDirection::Input, WireValue::I32(-2_147_483_647)),
        parameter(WireDirection::Output, WireValue::U64(0x0123_4567_89ab_cdef)),
        parameter(
            WireDirection::InputOutput,
            WireValue::I64(-9_223_372_036_854_775_807),
        ),
        parameter(WireDirection::Input, WireValue::Guid(guid)),
        parameter(
            WireDirection::InputOutput,
            WireValue::ByteArray((0u8..=255).collect()),
        ),
        parameter(
            WireDirection::InputOutput,
            WireValue::WideString("ASCII é  😀\0embedded".to_string()),
        ),
        parameter(
            WireDirection::Input,
            WireValue::U32Array(vec![0, 1, u32::MAX]),
        ),
        parameter(
            WireDirection::Output,
            WireValue::U64Array(vec![0, u64::MAX]),
        ),
    ];

    let encoded = encode_parameters(&parameters).unwrap();
    assert!(encoded.len() < MAX_MESSAGE_BYTES);
    assert_eq!(decode_parameters(&encoded).unwrap(), parameters);
    assert_eq!(
        decode_parameters(&encode_parameters(&[]).unwrap()).unwrap(),
        []
    );
}

#[test]
fn version_one_layout_is_bit_exact() {
    let encoded = encode_parameters(&[parameter(
        WireDirection::InputOutput,
        WireValue::U32(0x7856_3412),
    )])
    .unwrap();
    let expected = [
        b'X', b'W', b'I', b'R', // magic
        1, 0, // version
        0, 0, // flags and reserved
        1, 0, // parameter count
        0, 0, // header reserved
        3, 2, 0, 0, // input-output direction, u32 type, entry reserved
        4, 0, 0, 0, // payload byte length
        0x12, 0x34, 0x56, 0x78, // little-endian payload
    ];
    assert_eq!(encoded, expected);
}

#[test]
fn malformed_headers_types_directions_and_trailing_input_are_rejected() {
    let valid = encode_parameters(&[parameter(WireDirection::Input, WireValue::U32(7))]).unwrap();

    let mut bad_magic = valid.clone();
    bad_magic[0] = b'Z';
    assert!(matches!(
        decode_parameters(&bad_magic),
        Err(WireCodecError::Malformed(message)) if message == "bad magic"
    ));

    let mut bad_version = valid.clone();
    bad_version[4] = 2;
    assert!(matches!(
        decode_parameters(&bad_version),
        Err(WireCodecError::Malformed(message)) if message == "unsupported version"
    ));

    for index in [6usize, 7, 10, 11] {
        let mut bad_reserved = valid.clone();
        bad_reserved[index] = 1;
        assert!(matches!(
            decode_parameters(&bad_reserved),
            Err(WireCodecError::Malformed(message)) if message == "nonzero reserved field"
        ));
    }

    let mut too_many = valid.clone();
    too_many[8] = (MAX_PARAMETERS + 1) as u8;
    assert_eq!(
        decode_parameters(&too_many),
        Err(WireCodecError::TooManyParameters)
    );

    assert!(matches!(
        decode_parameters(&valid[..valid.len() - 1]),
        Err(WireCodecError::Malformed(message)) if message == "truncated input"
    ));

    let mut trailing = valid.clone();
    trailing.push(0);
    assert_eq!(
        decode_parameters(&trailing),
        Err(WireCodecError::TrailingBytes)
    );

    let unknown_direction = single_record(9, 2, &7u32.to_le_bytes());
    assert!(matches!(
        decode_parameters(&unknown_direction),
        Err(WireCodecError::Malformed(message)) if message == "unknown direction"
    ));

    let unknown_type = single_record(1, 99, &[]);
    assert!(matches!(
        decode_parameters(&unknown_type),
        Err(WireCodecError::Malformed(message)) if message == "unknown value type"
    ));

    let mut nonzero_entry_reserved = valid.clone();
    nonzero_entry_reserved[14] = 1;
    assert!(matches!(
        decode_parameters(&nonzero_entry_reserved),
        Err(WireCodecError::Malformed(message)) if message == "nonzero parameter reserved field"
    ));
}

#[test]
fn fixed_width_and_array_lengths_are_exact() {
    for (value_type, payload) in [
        (1u8, &[0u8; 3][..]),
        (2, &[0u8; 3][..]),
        (3, &[0u8; 7][..]),
        (4, &[0u8; 15][..]),
        (9, &[0u8; 3][..]),
        (10, &[0u8; 7][..]),
    ] {
        assert!(matches!(
            decode_parameters(&single_record(1, value_type, payload)),
            Err(WireCodecError::Malformed(message)) if message == "fixed-width scalar length mismatch"
        ));
    }

    for (value_type, payload) in [(7u8, &[0u8; 3][..]), (8, &[0u8; 7][..])] {
        assert!(matches!(
            decode_parameters(&single_record(1, value_type, payload)),
            Err(WireCodecError::Malformed(message)) if message.contains("array length")
        ));
    }
}

#[test]
fn utf16_strings_must_be_even_and_well_formed() {
    let odd = single_record(1, 6, &[b'a']);
    assert!(matches!(
        decode_parameters(&odd),
        Err(WireCodecError::Malformed(message)) if message == "odd UTF-16 byte length"
    ));

    let unpaired_high = single_record(1, 6, &0xd800u16.to_le_bytes());
    assert_eq!(
        decode_parameters(&unpaired_high),
        Err(WireCodecError::InvalidUtf16)
    );

    let valid_pair = [0xd83d_u16.to_le_bytes(), 0xde00_u16.to_le_bytes()].concat();
    assert_eq!(
        decode_parameters(&single_record(1, 6, &valid_pair)).unwrap()[0].value,
        WireValue::WideString("😀".to_string())
    );
}

#[test]
fn encode_and_decode_bounds_are_enforced_before_allocation() {
    let many =
        vec![parameter(WireDirection::Input, WireValue::ByteArray(Vec::new())); MAX_PARAMETERS + 1];
    assert_eq!(
        encode_parameters(&many),
        Err(WireCodecError::TooManyParameters)
    );

    for value in [
        WireValue::ByteArray(vec![0; MAX_ARRAY_BYTES + 1]),
        WireValue::U32Array(vec![0; MAX_ARRAY_BYTES / 4 + 1]),
        WireValue::U64Array(vec![0; MAX_ARRAY_BYTES / 8 + 1]),
        WireValue::WideString("a".repeat(MAX_STRING_BYTES / 2 + 1)),
    ] {
        assert!(matches!(
            encode_parameters(&[parameter(WireDirection::Input, value)]),
            Err(WireCodecError::ValueTooLarge(_))
        ));
    }

    let oversized_message = vec![
        parameter(
            WireDirection::Input,
            WireValue::ByteArray(vec![0; 16 * 1024])
        );
        MAX_PARAMETERS
    ];
    assert_eq!(
        encode_parameters(&oversized_message),
        Err(WireCodecError::MessageTooLarge)
    );

    let oversized_array = vec![0u8; MAX_ARRAY_BYTES + 1];
    assert!(matches!(
        decode_parameters(&single_record(1, 5, &oversized_array)),
        Err(WireCodecError::ValueTooLarge(_))
    ));

    let mut huge_len = single_record(1, 5, &[]);
    huge_len[16..20].copy_from_slice(&(MAX_ARRAY_BYTES as u32 + 1).to_le_bytes());
    assert!(matches!(
        decode_parameters(&huge_len),
        Err(WireCodecError::ValueTooLarge(_))
    ));
}
