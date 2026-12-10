    #[test]
    fn chooses_block_types_by_cost() {
        // Incompressible data falls back to stored blocks: five bytes of
        // overhead for one block.
        let random = noise(11, 1000);
        let packed = deflate(&random, 6).unwrap();
        assert_eq!(packed[0] & 7, 0b001, "final stored block");
        assert_eq!(packed.len(), random.len() + 5);
        // A long run is tiny.
        let zeros = deflate(&vec![0u8; 10_000], 6).unwrap();
        assert!(zeros.len() < 40, "{}", zeros.len());
        // Natural text uses dynamic Huffman codes.
        let text = deflate(&words(8, 30_000), 6).unwrap();
        assert_eq!(text[0] >> 1 & 3, 2);
        assert!(text.len() < 30_000 / 3);
        // A handful of bytes is cheaper with the fixed code.
        let tiny = deflate(b"hello hello hello hello", 6).unwrap();
        assert_eq!(tiny[0] >> 1 & 3, 1);
        // Level 0 always stores.
        let stored = deflate(&words(8, 1000), 0).unwrap();
        assert_eq!(stored[0] & 7, 0b001);
        assert_eq!(stored.len(), 1005);
    }

    /// Distances of the long matches; short accidental ones occur in noise.
    fn match_distances(data: &[u8]) -> Vec<u16> {
        Matcher::new(data, effort(9))
            .tokenize(0)
            .iter()
            .filter(|token| token.length >= 50)
            .map(|token| token.value)
            .collect()
    }

    #[test]
    fn window_distance_boundary() {
        let mut at_limit = noise(3, 100);
        at_limit.extend(noise(4, WINDOW - 100));
        at_limit.extend_from_slice(&noise(3, 100));
        assert_eq!(match_distances(&at_limit), [32768]);
        let packed = deflate(&at_limit, 9).unwrap();
        assert_eq!(inflate(&packed, LIMIT).unwrap(), at_limit);

        let mut beyond = noise(3, 100);
        beyond.extend(noise(4, WINDOW - 99));
        beyond.extend_from_slice(&noise(3, 100));
        assert_eq!(match_distances(&beyond), [] as [u16; 0]);
        let packed = deflate(&beyond, 9).unwrap();
        assert_eq!(inflate(&packed, LIMIT).unwrap(), beyond);
    }

    #[test]
    fn fixed_block_codes_use_all_288_lengths() {
        // Regression: canonical fixed codes for literals 144..=255 depend on
        // the reserved symbols 286 and 287, so the table must have 288
        // entries. 128 high-valued literals plus a match select a fixed block.
        let mut data: Vec<u8> = (0..128u32).map(|i| (i * 37 % 251) as u8 ^ 0x5a).collect();
        assert!(data.iter().any(|&b| b >= 144));
        let head = data[..12].to_vec();
        data.extend_from_slice(&head);
        let packed = deflate(&data, 6).unwrap();
        assert_eq!(packed[0] >> 1 & 3, 1, "a fixed block");
        assert_eq!(inflate(&packed, LIMIT).unwrap(), data);
    }

    #[test]
    fn preset_dictionary() {
        let dictionary = noise(21, 20_000);
        let data = dictionary[5_000..9_000].to_vec();
        let primed = deflate_with_dictionary(&data, &dictionary, 6).unwrap();
        let plain = deflate(&data, 6).unwrap();
        // Sixteen long matches into the dictionary versus stored noise.
        assert!(primed.len() < 100, "{}", primed.len());
        assert!(primed.len() < plain.len() / 20);
        assert_eq!(
            inflate_with_dictionary(&primed, &dictionary, LIMIT).unwrap(),
            data
        );
        // Without the dictionary the back references reach before the start.
        assert_eq!(inflate(&primed, LIMIT), Err(CompressError::Corrupt));
        // Only the last 32 KiB of a longer dictionary is visible.
        let long = noise(22, 100_000);
        let tail = long[long.len() - 3000..].to_vec();
        let packed = deflate_with_dictionary(&tail, &long, 6).unwrap();
        assert!(packed.len() < 100, "{}", packed.len());
        assert_eq!(
            inflate_with_dictionary(&packed, &long[long.len() - WINDOW..], LIMIT).unwrap(),
            tail
        );
        // A dictionary use that reaches beyond the 32 KiB window is not found.
        let early = long[..3000].to_vec();
        let packed = deflate_with_dictionary(&early, &long, 6).unwrap();
        assert!(packed.len() > early.len());
    }

    #[test]
    fn zlib_dictionary_id() {
        let dictionary = words(31, 5000);
        let data = dictionary[100..2000].to_vec();
        let mut deflater = Deflater::new(6, Container::Zlib)
            .unwrap()
            .with_dictionary(&dictionary)
            .unwrap();
        let mut packed = Vec::new();
        deflater.write(&data, &mut packed).unwrap();
        deflater.finish(&mut packed).unwrap();
        assert_eq!(packed[1] & 0x20, 0x20, "FDICT set");
        assert_eq!(&packed[2..6], &adler32(&dictionary).to_be_bytes());
        assert_eq!(
            zlib_decompress_with_dictionary(&packed, &dictionary, LIMIT).unwrap(),
            data
        );
        assert_eq!(
            zlib_decompress(&packed, LIMIT),
            Err(CompressError::Unsupported)
        );
        let mut wrong = dictionary.clone();
        wrong[0] ^= 1;
        assert_eq!(
            zlib_decompress_with_dictionary(&packed, &wrong, LIMIT),
            Err(CompressError::Corrupt)
        );
    }

    #[test]
    fn sync_flush_makes_data_available() {
        let mut deflater = Deflater::new(6, Container::Raw).unwrap();
        let mut packed = Vec::new();
        deflater.write(b"first part, ", &mut packed).unwrap();
        deflater.flush(&mut packed).unwrap();
        let mut decoder = Inflater::new(Container::Raw, LIMIT);
        let mut out = Vec::new();
        decoder.feed(&packed, &mut out).unwrap();
        assert_eq!(out, b"first part, ");
        let mark = packed.len();
        deflater.write(b"second part", &mut packed).unwrap();
        deflater.finish(&mut packed).unwrap();
        decoder.feed(&packed[mark..], &mut out).unwrap();
        decoder.finish().unwrap();
        assert_eq!(out, b"first part, second part");
    }

    #[test]
    fn output_limit_is_enforced() {
        let packed = deflate(&vec![0u8; 100_000], 6).unwrap();
        assert_eq!(inflate(&packed, 99_999), Err(CompressError::OutputTooLarge));
        assert_eq!(inflate(&packed, 100_000).unwrap().len(), 100_000);
        let stored = deflate(&noise(1, 5000), 0).unwrap();
        assert_eq!(inflate(&stored, 4999), Err(CompressError::OutputTooLarge));
    }

    #[test]
    fn every_truncation_is_reported() {
        for container in [Container::Raw, Container::Zlib, Container::Gzip] {
            let data = words(41, 3000);
            let packed = compress_with(container, &data, 6);
            for cut in 0..packed.len() {
                assert_eq!(
                    decompress_with(container, &packed[..cut]),
                    Err(CompressError::Truncated),
                    "{container:?} cut at {cut}"
                );
            }
            assert_eq!(decompress_with(container, &packed).unwrap(), data);
        }
    }

    #[test]
    fn bit_flips_never_yield_wrong_output() {
        let data = words(51, 1500);
        for container in [Container::Zlib, Container::Gzip] {
            let packed = compress_with(container, &data, 6);
            for byte in 0..packed.len() {
                for bit in 0..8 {
                    let mut damaged = packed.clone();
                    damaged[byte] ^= 1 << bit;
                    if let Ok(out) = decompress_with(container, &damaged) {
                        // Only bits no decoder looks at (padding, XFL, OS,
                        // mtime) may flip without detection.
                        assert_eq!(out, data, "{container:?} byte {byte} bit {bit}");
                    }
                }
            }
        }
    }

    struct Fixed {
        sink: BitSink,
    }

    fn sink() -> BitSink {
        BitSink {
            bytes: Vec::new(),
            accumulator: 0,
            count: 0,
        }
    }

    fn huffman(sink: &mut BitSink, code: u32, length: u32) {
        sink.put(reverse_bits(code, length), length);
    }

    impl Fixed {
        fn new() -> Self {
            let mut sink = sink();
            sink.put(1, 1);
            sink.put(1, 2);
            Self { sink }
        }

        fn symbol(&mut self, symbol: usize) {
            match symbol {
                0..=143 => huffman(&mut self.sink, 0x30 + symbol as u32, 8),
                144..=255 => huffman(&mut self.sink, 0x190 + (symbol - 144) as u32, 9),
                256..=279 => huffman(&mut self.sink, (symbol - 256) as u32, 7),
                _ => huffman(&mut self.sink, 0xc0 + (symbol - 280) as u32, 8),
            }
        }

        fn copy(&mut self, length: usize, distance: usize) {
            let ls = length_symbol(length);
            self.symbol(257 + ls);
            self.sink.put(
                (length - usize::from(LENGTH_BASE[ls])) as u32,
                u32::from(LENGTH_EXTRA[ls]),
            );
            let ds = distance_symbol(distance);
            huffman(&mut self.sink, ds as u32, 5);
            self.sink.put(
                (distance - usize::from(DIST_BASE[ds])) as u32,
                u32::from(DIST_EXTRA[ds]),
            );
        }

        fn finish(mut self) -> Vec<u8> {
            self.symbol(END_OF_BLOCK);
            self.sink.align();
            self.sink.bytes
        }
    }

    #[test]
    fn hand_built_fixed_blocks() {
        let mut block = Fixed::new();
        block.symbol(usize::from(b'a'));
        block.symbol(usize::from(b'b'));
        block.copy(10, 2);
        block.copy(258, 1);
        let out = inflate(&block.finish(), LIMIT).unwrap();
        let mut expected = b"ab".repeat(6);
        expected.extend(std::iter::repeat_n(b'b', 258));
        assert_eq!(out, expected);
    }

    #[test]
    fn rejects_invalid_fixed_block_symbols() {
        // Distance reaching before the start of the output.
        let mut block = Fixed::new();
        block.symbol(usize::from(b'a'));
        block.copy(3, 2);
        assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        // Length symbols 286 and 287 are reserved.
        for symbol in [286, 287] {
            let mut block = Fixed::new();
            block.symbol(usize::from(b'a'));
            block.symbol(symbol);
            assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        }
        // Distance codes 30 and 31 are reserved.
        for code in [30, 31] {
            let mut block = Fixed::new();
            block.symbol(usize::from(b'a'));
            block.symbol(257);
            huffman(&mut block.sink, code, 5);
            assert_eq!(inflate(&block.finish(), LIMIT), Err(CompressError::Corrupt));
        }
    }

    #[test]
    fn rejects_bad_stored_and_reserved_blocks() {
        // BTYPE 3 is reserved.
        assert_eq!(inflate(&[0x07], LIMIT), Err(CompressError::Corrupt));
        // LEN and NLEN must be complements.
        assert_eq!(
            inflate(&[0x01, 0x05, 0x00, 0x05, 0x00, 1, 2, 3, 4, 5], LIMIT),
            Err(CompressError::Corrupt)
        );
        // A valid empty stored block.
        assert_eq!(
            inflate(&[0x01, 0x00, 0x00, 0xff, 0xff], LIMIT).unwrap(),
            b""
        );
    }

