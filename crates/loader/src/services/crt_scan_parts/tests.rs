#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_scans_keep_the_total_input_bound_across_whitespace() {
        use crate::memory::MemoryPermissions;

        const FORMAT: u64 = 0x1000;
        const INPUT: u64 = 0x2000;
        let mut memory = GuestMemory::new();
        let mut bytes = vec![b' '; (1 << 20) + 3];
        bytes[(1 << 20) + 1..].copy_from_slice(b"7\0");
        memory
            .map_region_with_data(INPUT, bytes.len(), MemoryPermissions::READ_WRITE, &bytes)
            .unwrap();
        memory
            .map_region_with_data(FORMAT, 3, MemoryPermissions::READ_WRITE, b"%d\0")
            .unwrap();
        for count in [(1 << 20) + 3, u64::MAX] {
            let result = scan_string(&mut memory, 0, INPUT, count, FORMAT, 0, 0).unwrap();
            assert!(matches!(result, Ok(EOF)), "input count {count}");
        }
    }

    struct Slots {
        slots: Vec<u64>,
        next: usize,
        stores: Vec<(u64, Vec<u8>)>,
    }

    impl Target for Slots {
        fn argument(&mut self) -> Result<u64, MemoryError> {
            let slot = *self.slots.get(self.next).expect("enough arguments");
            self.next += 1;
            Ok(slot)
        }

        fn store(&mut self, address: u64, bytes: Vec<u8>) {
            self.stores.push((address, bytes));
        }
    }

    /// The assignments of one call, in order: address and bytes.
    type Stores = Vec<(u64, Vec<u8>)>;

    /// Scan `input` with the given slots as the `va_list`.
    fn run_with(
        format: &str,
        input: &[u8],
        slots: &[u64],
        secure: bool,
    ) -> Result<(Scanned, Stores), ScanError> {
        let mut source = Bytes {
            bytes: input,
            at: 0,
            text: false,
        };
        let mut target = Slots {
            slots: slots.to_vec(),
            next: 0,
            stores: Vec::new(),
        };
        let scanned = scan_source(format.as_bytes(), &mut source, &mut target, secure)?;
        assert_eq!(scanned.consumed, source.at as u64);
        Ok((scanned, target.stores))
    }

    /// Scan `input` with the addresses 1 to 6 as the destinations.
    fn run(format: &str, input: &str) -> Result<(Scanned, Stores), ScanError> {
        run_with(format, input.as_bytes(), &[1, 2, 3, 4, 5, 6], false)
    }

    fn result(format: &str, input: &str) -> i32 {
        run(format, input).unwrap().0.result
    }

    fn stored(format: &str, input: &str) -> Vec<Vec<u8>> {
        run(format, input)
            .unwrap()
            .1
            .into_iter()
            .map(|(_, bytes)| bytes)
            .collect()
    }

    fn int(value: i32) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }

    fn f32_bits(bytes: &[u8]) -> u32 {
        u32::from_le_bytes(bytes.try_into().unwrap())
    }

    fn f64_bits(bytes: &[u8]) -> u64 {
        u64::from_le_bytes(bytes.try_into().unwrap())
    }

    /// The host C library's `sscanf`, on cases whose result ISO C defines
    /// and the host follows. `tests/scanf/reference.py` wrote the file and
    /// says how each line is laid out and what it leaves out.
    #[test]
    fn results_match_the_host_c_library_on_defined_cases() {
        let vectors = include_str!("../../../tests/scanf/vectors.txt");
        let unhex = |text: &str| -> Vec<u8> {
            (0..text.len() / 2)
                .map(|at| u8::from_str_radix(&text[2 * at..2 * at + 2], 16).unwrap())
                .collect()
        };
        let mut cases = 0;
        let mut differences = Vec::new();
        for line in vectors.lines().filter(|line| !line.starts_with('#')) {
            let fields: Vec<&str> = line.split('\t').collect();
            let [format, input, result, stores] = fields[..] else {
                panic!("four fields: {line}");
            };
            let (format, input) = (unhex(format), unhex(input));
            let expected: Vec<Vec<u8>> = stores.split(',').map(unhex).collect();
            assert_eq!(expected.len(), 6, "{line}");
            let mut source = Bytes {
                bytes: &input,
                at: 0,
                text: false,
            };
            let mut target = Slots {
                slots: (1..=6).map(|index| index * 0x1000).collect(),
                next: 0,
                stores: Vec::new(),
            };
            let shown = format!(
                "{:?} on {:?}",
                String::from_utf8_lossy(&format),
                String::from_utf8_lossy(&input)
            );
            let scanned = match scan_source(&format, &mut source, &mut target, false) {
                Ok(scanned) => scanned,
                Err(error) => {
                    differences.push(format!("{shown}: {error:?}"));
                    continue;
                }
            };
            let mut buffers = [[0xAAu8; 256]; 6];
            for (address, bytes) in target.stores {
                let (index, offset) =
                    ((address / 0x1000 - 1) as usize, (address % 0x1000) as usize);
                buffers[index][offset..offset + bytes.len()].copy_from_slice(&bytes);
            }
            let got: Vec<Vec<u8>> = buffers
                .iter()
                .map(|buffer| {
                    let end = buffer
                        .iter()
                        .rposition(|&byte| byte != 0xAA)
                        .map_or(0, |at| at + 1);
                    buffer[..end].to_vec()
                })
                .collect();
            if scanned.result.to_string() != result || got != expected {
                differences.push(format!(
                    "{shown}: {} {:02x?}, host {result} {:02x?}",
                    scanned.result, got, expected
                ));
            }
            cases += 1;
        }
        assert!(
            differences.is_empty(),
            "{} differences:\n{}",
            differences.len(),
            differences.join("\n")
        );
        assert!(cases >= 4000, "{cases} cases");
    }

    #[test]
    fn eof_comes_only_from_an_input_failure_before_any_conversion() {
        // ISO C 7.21.6.2p16: EOF if an input failure occurs before the first
        // conversion (if any) has completed, else the items assigned.
        assert_eq!(result("%d", ""), EOF);
        assert_eq!(result("%d", "   \n"), EOF, "white space, then the end");
        assert_eq!(result("%d", "x"), 0, "a matching failure");
        assert_eq!(result("", ""), 0, "no directive reads anything");
        assert_eq!(result(" ", ""), 0, "a white-space directive never fails");
        assert_eq!(result("%d%d", "1"), 1);
        assert_eq!(result("a%d", "a"), EOF, "a literal is no conversion");
        assert_eq!(result("a%d", "b"), 0);
        assert_eq!(result("a", ""), EOF);
        assert_eq!(result("%%%d", "%"), EOF, "%% is no conversion");
        assert_eq!(result("%*d%d", "1"), 0, "a suppressed conversion completes");
        assert_eq!(result("%n%d", ""), EOF, "%n converts nothing");
        assert_eq!(result("%n%d", "x"), 0);
    }

    #[test]
    fn white_space_and_literals_leave_the_first_other_character_unread() {
        let (scanned, _) = run(" x", " \t\n\x0b\x0c\rxy").unwrap();
        assert_eq!(scanned.result, 0);
        assert_eq!(scanned.consumed, 7);
        assert!(!scanned.met_end);
        // A literal that differs stays unread.
        let (scanned, _) = run("ab", "ac").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 1));
        // A white-space directive that meets the end sets the indicator.
        let (scanned, _) = run("%d ", "5  ").unwrap();
        assert_eq!(
            (scanned.result, scanned.consumed, scanned.met_end),
            (1, 3, true)
        );
        // %% skips white space before its %.
        assert_eq!(result("%% %d", "  %7"), 1);
    }

    #[test]
    fn integers_follow_strtol_in_the_base_of_their_type() {
        assert_eq!(stored("%d", " -42"), [int(-42)]);
        assert_eq!(stored("%d", "+7"), [int(7)]);
        assert_eq!(stored("%i", "077"), [int(63)]);
        assert_eq!(stored("%i", "-0x1F"), [int(-31)]);
        assert_eq!(stored("%i", "09"), [int(0)], "octal stops at 9");
        assert_eq!(stored("%o", "777"), [int(511)]);
        assert_eq!(stored("%x", "0XfF"), [int(255)]);
        assert_eq!(stored("%X", "ff"), [int(255)]);
        assert_eq!(stored("%u", "4294967295"), [int(-1)]);
        assert_eq!(stored("%hhd", "-128"), [vec![0x80]]);
        assert_eq!(stored("%hu", "65535"), [vec![0xFF, 0xFF]]);
        assert_eq!(stored("%ld", "-2147483648"), [int(i32::MIN)]);
        assert_eq!(
            stored("%lld", "-9223372036854775808"),
            [i64::MIN.to_le_bytes().to_vec()]
        );
        assert_eq!(
            stored("%I64x", "ffffffffffffffff"),
            [u64::MAX.to_le_bytes().to_vec()]
        );
        for size in ["j", "z", "t"] {
            assert_eq!(
                stored(&format!("%{size}u"), "4294967296"),
                [(1u64 << 32).to_le_bytes().to_vec()],
                "{size}"
            );
        }
        assert_eq!(
            stored("%p", "0x0000000140001000"),
            [0x1_4000_1000u64.to_le_bytes().to_vec()]
        );
        assert_eq!(result("%p", "-1"), 0, "no sign for a pointer");
        // The widths count every character of the item, sign and prefix
        // included.
        assert_eq!(stored("%2d%d", "-123"), [int(-1), int(23)]);
        assert_eq!(stored("%1x%x", "0x5"), [int(0)], "x is no hex digit");
        assert_eq!(stored("%3x", "0x5f"), [int(5)]);
    }

    #[test]
    fn a_negative_unsigned_input_is_negated_in_the_strtoul_type() {
        assert_eq!(stored("%u", "-1"), [int(-1)]);
        assert_eq!(stored("%x", "-0x10"), [int(-16)]);
        assert_eq!(stored("%llu", "-1"), [u64::MAX.to_le_bytes().to_vec()]);
        assert_eq!(stored("%u", "-0"), [int(0)]);
        // strtoul returns 32 bits, which an unsigned short cannot hold.
        assert_eq!(run("%hu", "-1").unwrap_err(), ScanError::Unsupported);
        assert_eq!(run("%hhu", "256").unwrap_err(), ScanError::Unsupported);
    }

    #[test]
    fn values_the_destination_cannot_represent_stop_the_guest() {
        for (format, input) in [
            ("%d", "2147483648"),
            ("%d", "-2147483649"),
            ("%hhd", "128"),
            ("%hd", "-32769"),
            ("%u", "4294967296"),
            ("%lld", "9223372036854775808"),
            ("%llu", "18446744073709551616"),
            ("%i", "0x80000000"),
        ] {
            assert_eq!(
                run(format, input).unwrap_err(),
                ScanError::Unsupported,
                "{format} {input}"
            );
        }
        // A suppressed conversion assigns nothing, so nothing overflows.
        assert_eq!(result("%*d", "99999999999999999999999"), 0);
    }

    #[test]
    fn a_prefix_that_is_not_a_number_fails_and_stays_consumed() {
        // ISO C's longest-prefix rule: `0x` is a prefix of a hexadecimal
        // number, so it is the item, and it is not one.
        let (scanned, stores) = run("%x", "0xg").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 2));
        assert!(stores.is_empty());
        let (scanned, _) = run("%i", "0x").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 2));
        let (scanned, _) = run("%d", "-x").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 1));
        let (scanned, _) = run("%d", "-").unwrap();
        assert_eq!(
            (scanned.result, scanned.consumed),
            (0, 1),
            "not EOF: one character was read"
        );
        // The standard's own example: "100ergs" fails %f because 100e is
        // not a number, and "rgs" stays.
        let (scanned, _) = run("%f%s", "100ergs").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 4));
        let (scanned, _) = run("%f", "1e+").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 3));
        let (scanned, _) = run("%f", "infin").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 5));
        let (scanned, _) = run("%f", "nan(ab").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 6));
        let (scanned, _) = run("%f", "0x.p1").unwrap();
        assert_eq!(scanned.result, 0);
        let (scanned, _) = run("%f", "0x1p").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 4));
    }

    #[test]
    fn the_examples_of_the_standard_scan_as_it_says() {
        // ISO C 7.21.6.2, EXAMPLE 1: an int, a float and a string.
        let (scanned, stores) = run("%d%f%s", "25 54.32E-1 thompson").unwrap();
        assert_eq!(scanned.result, 3);
        assert_eq!(stores[0].1, int(25));
        assert_eq!(f32_bits(&stores[1].1), 5.432f32.to_bits());
        assert_eq!(stores[2].1, b"thompson\0");

        // EXAMPLE 2: widths, a suppressed field and a scanset.
        let (scanned, stores) = run("%2d%f%*d %[0123456789]", "56789 0123 56a72").unwrap();
        assert_eq!(scanned.result, 3);
        assert_eq!(stores[0].1, int(56));
        assert_eq!(f32_bits(&stores[1].1), 789.0f32.to_bits());
        assert_eq!(stores[2].1, b"56\0");
        assert_eq!(scanned.consumed, 13, "\"a72\" stays unread");

        // EXAMPLE 3, one call per line of its input.
        let format = "%f%20s of %20s";
        let one = |input: &str| run(format, input).unwrap();
        let (scanned, stores) = one("2 quarts of oil");
        assert_eq!(scanned.result, 3);
        assert_eq!(f32_bits(&stores[0].1), 2.0f32.to_bits());
        assert_eq!(
            (&stores[1].1[..], &stores[2].1[..]),
            (&b"quarts\0"[..], &b"oil\0"[..])
        );
        let (scanned, stores) = one("-12.8degrees Celsius");
        assert_eq!(scanned.result, 2);
        assert_eq!(f32_bits(&stores[0].1), (-12.8f32).to_bits());
        assert_eq!(stores[1].1, b"degrees\0");
        assert_eq!(one("lots of luck").0.result, 0);
        assert_eq!(one("10.0LBS of\ndirt").0.result, 3);
        assert_eq!(one("100ergs of energy").0.result, 0);
        assert_eq!(one("").0.result, EOF);
    }

    #[test]
    fn n_stores_the_characters_read_so_far_and_is_not_counted() {
        let (scanned, stores) = run("%d%n %n%c%hhn", "12   x").unwrap();
        assert_eq!(scanned.result, 2);
        assert_eq!(stores[0].1, int(12));
        assert_eq!(stores[1].1, int(2));
        assert_eq!(stores[2].1, int(5));
        assert_eq!(stores[3].1, b"x");
        assert_eq!(stores[4].1, [6]);
        assert_eq!(stored("%lln", ""), [0u64.to_le_bytes().to_vec()]);
        for format in ["%*n", "%2n", "%Ln"] {
            assert_eq!(
                run(format, "").unwrap_err(),
                ScanError::Unsupported,
                "{format}"
            );
        }
    }

    #[test]
    fn characters_strings_and_scansets_store_what_they_matched() {
        assert_eq!(
            stored("%c", " x"),
            [b" ".to_vec()],
            "no white space is skipped"
        );
        assert_eq!(stored("%3c", "abcd"), [b"abc".to_vec()], "no terminator");
        assert_eq!(stored("%hc", "z"), [b"z".to_vec()], "h is single-byte");
        assert_eq!(stored("%s", "  word next"), [b"word\0".to_vec()]);
        assert_eq!(
            stored("%3s%s", "abcdef"),
            [b"abc\0".to_vec(), b"def\0".to_vec()]
        );
        assert_eq!(stored("%[a-c]", "abcd"), [b"abc\0".to_vec()]);
        assert_eq!(
            stored("%[c-a]", "abcd"),
            [b"abc\0".to_vec()],
            "a range in either order"
        );
        assert_eq!(stored("%[]a]", "]a]b"), [b"]a]\0".to_vec()]);
        assert_eq!(stored("%[^]x]", "ab]"), [b"ab\0".to_vec()]);
        assert_eq!(stored("%[-a]", "-a-b"), [b"-a-\0".to_vec()]);
        assert_eq!(stored("%[a-]", "a-b"), [b"a-\0".to_vec()]);
        assert_eq!(
            stored("%[^\n]%c", "line one\nrest"),
            [b"line one\0".to_vec(), b"\n".to_vec()]
        );
        assert_eq!(stored("%2[0-9]", "12345"), [b"12\0".to_vec()]);
        // A scanset skips no white space, and an empty match fails.
        assert_eq!(result("%[a]", " a"), 0);
        assert_eq!(result("%[a]", ""), EOF);
        assert_eq!(result("%s", ""), EOF);
        assert_eq!(result("%c", ""), EOF);
        // Bytes above 0x7F are characters like any other.
        assert_eq!(
            stored("%s", "\u{e9}t\u{e9}"),
            [b"\xc3\xa9t\xc3\xa9\0".to_vec()]
        );
        // Suppressed fields read their input and take no argument.
        assert_eq!(
            stored("%*s %*c%*[a-z]%s", "skip !abc end"),
            [b"end\0".to_vec()]
        );
    }

    #[test]
    fn incomplete_character_fields_consume_input_without_an_assignment() {
        let (scanned, stores) = run("%3c", "ab").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (0, 2));
        assert!(scanned.met_end);
        assert!(stores.is_empty());

        let (scanned, stores) = run("%3c", "").unwrap();
        assert_eq!((scanned.result, scanned.consumed), (EOF, 0));
        assert!(scanned.met_end);
        assert!(stores.is_empty());

        for format in ["%d %2c%n", "%d %*2c%n"] {
            let (scanned, stores) = run(format, "7 x").unwrap();
            assert_eq!((scanned.result, scanned.consumed), (1, 3), "{format}");
            assert!(scanned.met_end, "{format}");
            assert_eq!(stores.len(), 1, "{format}");
            assert_eq!(stores[0].1, int(7), "{format}");
        }
    }

    #[test]
    fn what_is_undefined_or_undocumented_stops_the_guest() {
        for (format, input) in [
            ("%0d", "1"),
            ("%Id", "1"),
            ("%I32d", "1"),
            ("%y", "1"),
            ("%", "1"),
            ("%[abc", "a"),
            ("%[a-c-e]", "a"),
            ("%lc", "é"),
            ("%ls", "é"),
            ("%ll[a]", "a"),
            ("%hhC", "a"),
            ("%llS", "a"),
            ("%hhc", "a"),
            ("%Ld", "1"),
            ("%hf", "1"),
            ("%llf", "1"),
            ("%lp", "1"),
            ("%5%", "%"),
            ("%*%", "%"),
        ] {
            assert_eq!(
                run(format, input).unwrap_err(),
                ScanError::Unsupported,
                "{format:?} {input:?}"
            );
        }
    }

    #[test]
    fn the_secure_forms_take_an_unsigned_size_after_each_buffer() {
        let secure = |format: &str, input: &str, slots: &[u64]| {
            run_with(format, input.as_bytes(), slots, true)
        };
        // The size's upper half is not part of it.
        let (scanned, stores) =
            secure("%s %c", "abc d", &[0x10, 0xFFFF_FFFF_0000_0004, 0x20, 1]).unwrap();
        assert_eq!(scanned.result, 2);
        assert_eq!(stores, [(0x10, b"abc\0".to_vec()), (0x20, b"d".to_vec())]);
        assert_eq!(
            secure("%[a-z]", "abcd", &[0x10, 5]).unwrap().1,
            [(0x10, b"abcd\0".to_vec())]
        );
        // A field that does not fit: Microsoft documents only that nothing is
        // written, so the guest stops.
        assert_eq!(
            secure("%s", "abcd", &[0x10, 4]).unwrap_err(),
            ScanError::Unsupported
        );
        assert_eq!(
            secure("%2c", "ab", &[0x10, 1]).unwrap_err(),
            ScanError::Unsupported
        );
        assert_eq!(
            secure("%c", "a", &[0x10, 0]).unwrap_err(),
            ScanError::Unsupported
        );
        // A width keeps a long token within the buffer.
        assert_eq!(
            secure("%3s", "abcdef", &[0x10, 4]).unwrap().1,
            [(0x10, b"abc\0".to_vec())]
        );
        // Numbers take no size, and a suppressed field takes no argument.
        assert_eq!(secure("%*s%d", "x 5", &[0x30]).unwrap().1, [(0x30, int(5))]);
    }

    #[test]
    fn decimal_input_is_rounded_once_into_float_or_double() {
        let float = |input: &str| f32_bits(&stored("%f", input)[0]);
        let double = |input: &str| f64_bits(&stored("%lf", input)[0]);
        assert_eq!(float("0.1"), 0.1f32.to_bits());
        assert_eq!(double("0.1"), 0.1f64.to_bits());
        assert_eq!(f64_bits(&stored("%Lf", "0.1")[0]), 0.1f64.to_bits());
        for format in ["%e", "%E", "%F", "%g", "%G", "%a", "%A"] {
            assert_eq!(
                f32_bits(&stored(format, "1.5")[0]),
                1.5f32.to_bits(),
                "{format}"
            );
        }
        // 1 + 2^-24 + 10^-20 is a little above half way between two
        // floats. A double would round it to the tie 1 + 2^-24, and a float
        // from that to 1. Rounded once, it is 1 + 2^-23.
        let text = "1.000000059604644775400625";
        assert_eq!(float(text), 0x3F80_0001);
        assert_eq!(double("1e400"), f64::INFINITY.to_bits());
        assert_eq!(double("-1e400"), f64::NEG_INFINITY.to_bits());
        assert_eq!(double("1e-400"), 0);
        assert_eq!(double("-0"), (-0.0f64).to_bits());
        assert_eq!(double(".5"), 0.5f64.to_bits());
        assert_eq!(double("5."), 5.0f64.to_bits());
        assert_eq!(double("2.5e+3"), 2500.0f64.to_bits());
        assert_eq!(
            double("4.9406564584124654e-324"),
            1,
            "the smallest subnormal"
        );
        // Width cuts the item.
        assert_eq!(
            stored("%3lf%lf", "1.25"),
            [
                1.2f64.to_bits().to_le_bytes().to_vec(),
                5.0f64.to_bits().to_le_bytes().to_vec()
            ]
        );
    }

    #[test]
    fn infinities_and_nans_are_read_in_any_case() {
        let double = |input: &str| f64_bits(&stored("%lf", input)[0]);
        assert_eq!(double("inf"), f64::INFINITY.to_bits());
        assert_eq!(double("-INFINITY"), f64::NEG_INFINITY.to_bits());
        assert_eq!(double("InFiNiTy"), f64::INFINITY.to_bits());
        assert_eq!(double("nan"), 0x7FF8_0000_0000_0000);
        assert_eq!(double("-NaN(chars_09)"), 0xFFF8_0000_0000_0000);
        assert_eq!(f32_bits(&stored("%f", "nan")[0]), 0x7FC0_0000);
        assert_eq!(f32_bits(&stored("%f", "-inf")[0]), 0xFF80_0000);
        // "inf" followed by something else than "inity" is an infinity, and
        // the rest stays.
        let (scanned, stores) = run("%lf%s", "info").unwrap();
        assert_eq!(scanned.result, 2);
        assert_eq!(stores[1].1, b"o\0");
    }

    #[test]
    fn hexadecimal_input_is_rounded_to_nearest_even() {
        let double = |input: &str| f64_bits(&stored("%la", input)[0]);
        let float = |input: &str| f32_bits(&stored("%a", input)[0]);
        assert_eq!(double("0x1.8p3"), 12.0f64.to_bits());
        assert_eq!(double("0X.8P1"), 1.0f64.to_bits());
        assert_eq!(
            double("0x10"),
            16.0f64.to_bits(),
            "the exponent is optional"
        );
        assert_eq!(double("-0x0p0"), (-0.0f64).to_bits());
        assert_eq!(double("0x1p-1074"), 1);
        assert_eq!(
            double("0x1p-1075"),
            0,
            "half the smallest subnormal ties to zero"
        );
        assert_eq!(double("0x1.8p-1075"), 1, "more than half rounds up");
        assert_eq!(
            double("0x1.00000000000000000001p-1075"),
            1,
            "the sticky digits count"
        );
        assert_eq!(double("0x3p-1075"), 2, "1.5 subnormal units tie to even");
        assert_eq!(double("0x1p-1022"), 0x0010_0000_0000_0000);
        assert_eq!(
            double("0x0.fffffffffffff8p-1022"),
            0x0010_0000_0000_0000,
            "rounds up to the smallest normal"
        );
        assert_eq!(double("0x1.fffffffffffffp1023"), f64::MAX.to_bits());
        assert_eq!(double("0x1.fffffffffffff8p1023"), f64::INFINITY.to_bits());
        assert_eq!(double("0x1p1024"), f64::INFINITY.to_bits());
        assert_eq!(double("0x1p-99999999999999999999"), 0);
        assert_eq!(double("0x00000000000000000000001p0"), 1.0f64.to_bits());
        // More digits than the 64 bits kept: Rust rounds an integer to the
        // nearest double, ties to even, too.
        assert_eq!(
            double("0x123456789abcdef0123p0"),
            (0x123_4567_89ab_cdef_0123_u128 as f64).to_bits()
        );
        assert_eq!(float("0x1.000001p0"), 0x3F80_0000, "a tie to even, down");
        assert_eq!(float("0x1.000003p0"), 0x3F80_0002, "a tie to even, up");
        assert_eq!(float("0x1.0000011p0"), 0x3F80_0001);
        assert_eq!(float("0x1p-149"), 1);
        assert_eq!(float("0x1p-150"), 0);
        assert_eq!(float("0x1.fffffep127"), f32::MAX.to_bits());
        assert_eq!(float("0x1.ffffffp127"), f32::INFINITY.to_bits());
    }

    /// A text-mode stream: CR LF is one line feed, a CR alone stays, and
    /// CTRL+Z ends the input. The position counts bytes of the file.
    #[test]
    fn text_mode_reads_cr_lf_as_a_line_feed_and_stops_at_ctrl_z() {
        let text = |format: &str, input: &[u8]| {
            let mut source = Bytes {
                bytes: input,
                at: 0,
                text: true,
            };
            let mut target = Slots {
                slots: vec![1, 2, 3],
                next: 0,
                stores: Vec::new(),
            };
            let scanned = scan_source(format.as_bytes(), &mut source, &mut target, false).unwrap();
            let stores: Vec<Vec<u8>> = target.stores.into_iter().map(|(_, bytes)| bytes).collect();
            (scanned, stores, source.at)
        };
        let (scanned, stores, at) = text("%c%c%n", b"\r\nx");
        assert_eq!(scanned.result, 2);
        assert_eq!(stores, [b"\n".to_vec(), b"x".to_vec(), int(2)]);
        assert_eq!(at, 3, "two characters, three bytes");
        let (scanned, stores, at) = text("%[^\n]%c", b"a\rb\r\n");
        assert_eq!(scanned.result, 2);
        assert_eq!(stores, [b"a\rb\0".to_vec(), b"\n".to_vec()]);
        assert_eq!(at, 5);
        let (scanned, stores, at) = text("%d%d", b"12\x1a 34");
        assert_eq!(scanned.result, 1, "CTRL+Z is the end");
        assert!(scanned.met_end);
        assert_eq!(stores, [int(12)]);
        assert_eq!(at, 2, "CTRL+Z stays unread");
        let (scanned, _, at) = text("%d", b"\x1a5");
        assert_eq!(scanned.result, EOF);
        assert_eq!(at, 0);
        // A binary stream reads both bytes and CTRL+Z as characters.
        let mut source = Bytes {
            bytes: b"\r\n\x1a",
            at: 0,
            text: false,
        };
        let mut target = Slots {
            slots: vec![1],
            next: 0,
            stores: Vec::new(),
        };
        let scanned = scan_source(b"%3c", &mut source, &mut target, false).unwrap();
        assert_eq!(scanned.result, 1);
        assert_eq!(target.stores[0].1, b"\r\n\x1a");
    }
}
