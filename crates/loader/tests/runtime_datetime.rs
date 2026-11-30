// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded en-US `GetDateFormatEx` and `GetTimeFormatEx` calls from translated
//! guest code. Expected strings come from the public format-picture
//! documentation and the caller-supplied `SYSTEMTIME`, not from the handlers.

mod support;

use support::{Guest, SCRATCH};

const DATE_API: &str = "api-ms-win-core-datetime-l1-1-1.dll";
const IMPORTS: &[(&str, &str)] = &[
    ("kernel32.dll", "GetLastError"),
    (DATE_API, "GetDateFormatEx"),
    (DATE_API, "GetTimeFormatEx"),
];

const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
const LOCALE_NOUSEROVERRIDE: u64 = 0x8000_0000;
const TIME_NOSECONDS: u64 = 0x0000_0002;
const TIME_NOTIMEMARKER: u64 = 0x0000_0004;
const TIME_FORCE24HOURFORMAT: u64 = 0x0000_0008;

const TIME: u64 = SCRATCH + 0x100;
const TEXT: u64 = SCRATCH + 0x200;
const PICTURE: u64 = SCRATCH + 0x300;
const LOCALE: u64 = SCRATCH + 0x400;

fn system_time(guest: &mut Guest, fields: [u16; 8]) {
    for (index, field) in fields.into_iter().enumerate() {
        guest
            .memory
            .write_u16(TIME + index as u64 * 2, field)
            .unwrap();
    }
}

fn wide_at(guest: &mut Guest, address: u64, text: &str) {
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(address, &bytes).unwrap();
}

fn string_at(guest: &Guest, address: u64) -> String {
    let units: Vec<u16> = (0..64)
        .map(|index| guest.u16_at(address + index * 2))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16(&units).unwrap()
}

fn date(guest: &mut Guest, flags: u64, picture: u64, buffer: u64, capacity: u64) -> u64 {
    guest.call(
        "GetDateFormatEx",
        &[LOCALE, flags, TIME, picture, buffer, capacity, 0],
    )
}

fn time(guest: &mut Guest, flags: u64, picture: u64, buffer: u64, capacity: u64) -> u64 {
    guest.call(
        "GetTimeFormatEx",
        &[LOCALE, flags, TIME, picture, buffer, capacity],
    )
}

#[test]
fn date_uses_the_numeric_short_picture_and_reports_its_size() {
    let mut guest = Guest::new(IMPORTS, &[]);
    wide_at(&mut guest, LOCALE, "en-US");
    system_time(&mut guest, [2024, 2, 4, 29, 13, 5, 7, 250]);

    // cchDate 0 asks for the required count, including the terminator, and
    // leaves the caller's buffer alone.
    for index in 0..8 {
        guest.memory.write_u8(TEXT + index, 0xAA).unwrap();
    }
    assert_eq!(date(&mut guest, 0, 0, TEXT, 0), 10);
    assert_eq!(guest.memory.read_u8(TEXT).unwrap(), 0xAA);

    assert_eq!(date(&mut guest, 0, 0, TEXT, 10), 10);
    assert_eq!(string_at(&guest, TEXT), "2/29/2024");
    assert_eq!(guest.u16_at(TEXT + 18), 0);

    // One unit short is a documented ERROR_INSUFFICIENT_BUFFER failure.
    assert_eq!(date(&mut guest, 0, 0, TEXT, 9), 0);
    assert_eq!(guest.error(), ERROR_INSUFFICIENT_BUFFER);
}

#[test]
fn explicit_pictures_are_formatted_with_quotes_and_escapes() {
    let mut guest = Guest::new(IMPORTS, &[]);
    system_time(&mut guest, [2024, 2, 4, 29, 13, 5, 7, 250]);
    wide_at(&mut guest, PICTURE, "yyyy'-'MM'-'dd");
    assert_eq!(date(&mut guest, 0, PICTURE, TEXT, 16), 11);
    assert_eq!(string_at(&guest, TEXT), "2024-02-29");

    // A backslash escapes the next unit. A quote inside a quoted literal is
    // doubled, as in the public GetDateFormatEx documentation.
    wide_at(&mut guest, PICTURE, "yyyy\\/MM");
    assert_eq!(date(&mut guest, 0, PICTURE, TEXT, 16), 8);
    assert_eq!(string_at(&guest, TEXT), "2024/02");

    wide_at(&mut guest, PICTURE, "MM ''''yy");
    assert_eq!(
        date(&mut guest, LOCALE_NOUSEROVERRIDE, PICTURE, TEXT, 16),
        7
    );
    assert_eq!(string_at(&guest, TEXT), "02 '24");
}

#[test]
fn unsupported_pictures_locales_and_dates_fail_explicitly() {
    let mut guest = Guest::new(IMPORTS, &[]);
    system_time(&mut guest, [2024, 2, 4, 29, 13, 5, 7, 250]);

    // Month and weekday names need locale data Xenora does not model.
    wide_at(&mut guest, PICTURE, "MMMM d, yyyy");
    assert_eq!(date(&mut guest, 0, PICTURE, TEXT, 64), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);

    wide_at(&mut guest, LOCALE, "fr-FR");
    assert_eq!(date(&mut guest, 0, 0, TEXT, 64), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);
    wide_at(&mut guest, LOCALE, "en-US");

    system_time(&mut guest, [2023, 2, 4, 29, 13, 5, 7, 250]);
    assert_eq!(date(&mut guest, 0, 0, TEXT, 64), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);
}

#[test]
fn time_honours_seconds_marker_and_24_hour_flags() {
    let mut guest = Guest::new(IMPORTS, &[]);
    wide_at(&mut guest, LOCALE, "en-US");
    system_time(&mut guest, [2024, 2, 4, 29, 13, 5, 7, 250]);

    assert_eq!(time(&mut guest, 0, 0, TEXT, 16), 11);
    assert_eq!(string_at(&guest, TEXT), "1:05:07 PM");

    assert_eq!(time(&mut guest, TIME_NOSECONDS, 0, TEXT, 16), 8);
    assert_eq!(string_at(&guest, TEXT), "1:05 PM");

    assert_eq!(
        time(
            &mut guest,
            TIME_FORCE24HOURFORMAT | TIME_NOSECONDS,
            0,
            TEXT,
            16
        ),
        6
    );
    assert_eq!(string_at(&guest, TEXT), "13:05");

    assert_eq!(
        time(
            &mut guest,
            TIME_FORCE24HOURFORMAT | TIME_NOTIMEMARKER | TIME_NOSECONDS,
            0,
            TEXT,
            16
        ),
        6
    );
    assert_eq!(string_at(&guest, TEXT), "13:05");

    // Midnight is "12" in 12-hour form and "00" in 24-hour form.
    system_time(&mut guest, [2024, 2, 4, 29, 0, 5, 7, 250]);
    assert_eq!(time(&mut guest, 0, 0, TEXT, 16), 12);
    assert_eq!(string_at(&guest, TEXT), "12:05:07 AM");
    assert_eq!(time(&mut guest, TIME_FORCE24HOURFORMAT, 0, TEXT, 16), 9);
    assert_eq!(string_at(&guest, TEXT), "00:05:07");

    system_time(&mut guest, [2024, 2, 4, 29, 24, 5, 7, 250]);
    assert_eq!(time(&mut guest, 0, 0, TEXT, 16), 0);
    assert_eq!(guest.error(), ERROR_INVALID_PARAMETER);
}
