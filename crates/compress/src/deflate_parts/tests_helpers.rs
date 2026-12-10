    use super::*;
    use crate::crc32::crc32;

    const LIMIT: usize = 16 * 1024 * 1024;

    fn xorshift(seed: u64) -> impl FnMut() -> u64 {
        let mut state = seed.max(1);
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut next = xorshift(seed);
        (0..len).map(|_| (next() >> 24) as u8).collect()
    }

    fn words(seed: u64, len: usize) -> Vec<u8> {
        const LIST: [&str; 12] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
            "lambda", "mu",
        ];
        let mut next = xorshift(seed);
        let mut out = Vec::new();
        while out.len() < len {
            out.extend_from_slice(LIST[(next() >> 20) as usize % LIST.len()].as_bytes());
            out.push(b' ');
        }
        out.truncate(len);
        out
    }

    fn samples() -> Vec<(&'static str, Vec<u8>)> {
        let mut far = noise(3, 100);
        far.extend(noise(4, WINDOW - 100));
        far.extend_from_slice(&noise(3, 100));
        let mut mixed = words(5, 20_000);
        mixed.extend(noise(6, 5_000));
        mixed.extend(vec![0u8; 30_000]);
        mixed.extend(words(5, 20_000));
        vec![
            ("empty", Vec::new()),
            ("one", vec![7]),
            ("three-equal", vec![9, 9, 9]),
            ("ab-odd", b"ab".repeat(1001)),
            ("zeros", vec![0; 100_000]),
            ("words", words(1, 90_000)),
            ("noise", noise(2, 70_000)),
            ("window-edge", far),
            ("mixed", mixed),
        ]
    }

    #[test]
    fn adler32_known_values() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        // Long enough to need the periodic modulo reduction.
        assert_eq!(adler32(&[0xff; 100_000]), 0x149a_302c);
        let mut state = 1;
        for piece in [&b"Wiki"[..], b"pe", b"dia"] {
            state = adler32_update(state, piece);
        }
        assert_eq!(state, 0x11e6_0398);
    }

    fn compress_with(container: Container, input: &[u8], level: u8) -> Vec<u8> {
        let mut deflater = Deflater::new(level, container).unwrap();
        let mut out = Vec::new();
        deflater.write(input, &mut out).unwrap();
        deflater.finish(&mut out).unwrap();
        out
    }

    fn decompress_with(container: Container, input: &[u8]) -> Result<Vec<u8>> {
        match container {
            Container::Raw => inflate(input, LIMIT),
            Container::Zlib => zlib_decompress(input, LIMIT),
            Container::Gzip => gzip_decompress(input, LIMIT),
        }
    }

    #[test]
    fn round_trips_every_level_and_container() {
        for (name, data) in samples() {
            let big = data.len() > 40_000;
            for level in 0..=9u8 {
                if big && !matches!(level, 0 | 1 | 5 | 9) {
                    continue;
                }
                for container in [Container::Raw, Container::Zlib, Container::Gzip] {
                    let packed = compress_with(container, &data, level);
                    let unpacked = decompress_with(container, &packed)
                        .unwrap_or_else(|e| panic!("{name} level {level} {container:?}: {e:?}"));
                    assert!(unpacked == data, "{name} level {level} {container:?}");
                }
            }
        }
    }

    #[test]
    fn random_structures_round_trip() {
        let mut next = xorshift(0x5eed);
        for round in 0..150 {
            let len = (next() % 6000) as usize;
            let mut data = Vec::new();
            while data.len() < len {
                let piece = (next() % 700) as usize + 1;
                match next() % 4 {
                    0 => data.extend(std::iter::repeat_n((next() >> 8) as u8, piece)),
                    1 => data.extend(noise(next(), piece)),
                    2 => data.extend(words(next(), piece)),
                    _ => {
                        if !data.is_empty() {
                            let back = 1 + (next() as usize % data.len());
                            let start = data.len() - back;
                            for index in 0..piece {
                                data.push(data[start + index % back]);
                            }
                        }
                    }
                }
            }
            data.truncate(len);
            let level = (next() % 10) as u8;
            let container =
                [Container::Raw, Container::Zlib, Container::Gzip][(next() % 3) as usize];
            let packed = compress_with(container, &data, level);
            let unpacked = decompress_with(container, &packed).unwrap_or_else(|e| {
                panic!(
                    "round {round} level {level} {container:?} len {}: {e:?}",
                    data.len()
                )
            });
            assert_eq!(unpacked, data, "round {round} level {level} {container:?}");
        }
    }

    #[test]
    fn level_out_of_range_is_rejected() {
        assert!(matches!(
            Deflater::new(10, Container::Raw),
            Err(CompressError::Unsupported)
        ));
    }

    // Vectors produced by CPython's zlib module (`zlib.compress`,
    // `zlib.compressobj(.., -15)` and `gzip.GzipFile`), an implementation
    // independent of this one.
    const ZLIB_STORED: &[u8] = &[
        0x78, 0x01, 0x01, 0x05, 0x00, 0xfa, 0xff, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x06, 0x2c, 0x02,
        0x15,
    ];
    const ZLIB_FIXED: &[u8] = &[
        0x78, 0xda, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08,
        0xb1,
    ];
    const GZIP_NAMED: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x08, 0xd2, 0x02, 0x96, 0x49, 0x02, 0xff, 0x61, 0x2e, 0x74, 0x78, 0x74,
        0x00, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0xe3, 0x51, 0x3d, 0x8d,
        0x17, 0x00, 0x00, 0x00,
    ];
    const RAW_DYNAMIC: &[u8] = &[
        0x6d, 0x52, 0x5b, 0x0e, 0x80, 0x30, 0x08, 0xbb, 0x8a, 0x57, 0xdb, 0x22, 0x51, 0x93, 0xf9,
        0x48, 0xf4, 0x8b, 0xd3, 0xab, 0xc1, 0xd1, 0x8e, 0xf9, 0x21, 0x61, 0x5d, 0x07, 0xa5, 0x28,
        0x57, 0x1a, 0xae, 0x59, 0x9e, 0x28, 0xc7, 0xb9, 0x94, 0x7d, 0x1b, 0x38, 0x9f, 0xd2, 0xba,
        0xd6, 0x7b, 0x15, 0xa7, 0x8e, 0x52, 0x88, 0x64, 0x98, 0x51, 0xdf, 0x2c, 0x7b, 0xf8, 0x78,
        0xcf, 0x97, 0xca, 0x31, 0xc7, 0x46, 0x86, 0xf5, 0xed, 0x08, 0xf7, 0x97, 0xa8, 0xce, 0x0a,
        0x32, 0x08, 0x06, 0xb0, 0x14, 0xba, 0xb4, 0x98, 0x7d, 0x0a, 0xae, 0xc9, 0x23, 0x32, 0xfb,
        0x53, 0x51, 0x4d, 0x69, 0x66, 0x65, 0x46, 0xe3, 0x08, 0xcc, 0x6c, 0xb2, 0xfa, 0x5a, 0xa3,
        0x33, 0x8d, 0x13, 0x86, 0x99, 0x1e, 0xcb, 0x19, 0xa1, 0x25, 0xc0, 0xe0, 0xb0, 0x17, 0x0d,
        0xd3, 0x67, 0x9c, 0xfb, 0x16, 0xff, 0xa3, 0x71, 0x64, 0x29, 0xfc, 0x77, 0x40, 0x84, 0x56,
        0x11, 0xd8, 0x0f, 0xa6, 0xd3, 0x3f, 0x49, 0xa1, 0x77, 0x67, 0x85, 0x57, 0x84, 0xcf, 0x5e,
        0xe7, 0x06,
    ];

    fn dynamic_plaintext() -> Vec<u8> {
        const LIST: [&str; 8] = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
        ];
        let mut state = 12_345u64;
        let mut parts = Vec::new();
        for _ in 0..120 {
            state = (state * 1_103_515_245 + 12_345) & 0x7fff_ffff;
            parts.push(LIST[((state >> 8) % 8) as usize]);
        }
        parts.join(" ").into_bytes()
    }

    #[test]
    fn decodes_vectors_from_an_independent_zlib() {
        assert_eq!(zlib_decompress(ZLIB_STORED, LIMIT).unwrap(), b"hello");
        assert_eq!(
            zlib_decompress(ZLIB_FIXED, LIMIT).unwrap(),
            b"hello hello hello hello"
        );
        assert_eq!(
            gzip_decompress(GZIP_NAMED, LIMIT).unwrap(),
            b"hello hello hello hello"
        );
        let text = dynamic_plaintext();
        assert_eq!(crc32(&text), 0x513a_4112);
        assert_eq!(RAW_DYNAMIC[0] >> 1 & 3, 2, "vector is a dynamic block");
        assert_eq!(inflate(RAW_DYNAMIC, LIMIT).unwrap(), text);
        let members = gzip_members(GZIP_NAMED, LIMIT).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].0.name.as_deref(), Some(&b"a.txt"[..]));
        assert_eq!(members[0].0.modified, 1_234_567_890);
        assert_eq!(members[0].0.os, 255);
        assert_eq!(members[0].0.extra_flags, 2);
    }

    #[test]
    fn streaming_in_tiny_pieces_matches_one_shot() {
        let text = dynamic_plaintext();
        let mut cases: Vec<(Container, Vec<u8>, Vec<u8>)> = vec![
            (Container::Zlib, ZLIB_STORED.to_vec(), b"hello".to_vec()),
            (
                Container::Zlib,
                ZLIB_FIXED.to_vec(),
                b"hello hello hello hello".to_vec(),
            ),
            (
                Container::Gzip,
                GZIP_NAMED.to_vec(),
                b"hello hello hello hello".to_vec(),
            ),
            (Container::Raw, RAW_DYNAMIC.to_vec(), text.clone()),
        ];
        for (name, data) in samples().into_iter().filter(|(_, d)| d.len() < 30_000) {
            for container in [Container::Raw, Container::Zlib, Container::Gzip] {
                let _ = name;
                cases.push((container, compress_with(container, &data, 6), data.clone()));
            }
        }
        for (container, packed, expected) in cases {
            for step in [1usize, 2, 3, 7, 1000] {
                let mut decoder = Inflater::new(container, LIMIT);
                let mut out = Vec::new();
                for piece in packed.chunks(step) {
                    decoder.feed(piece, &mut out).unwrap();
                }
                decoder.finish().unwrap();
                assert!(out == expected, "{container:?} step {step}");
            }
        }
    }

