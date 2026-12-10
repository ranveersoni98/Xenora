    /// A final dynamic block whose code-length code gives symbols 0..=3 two
    /// bits each, so literal and distance lengths up to 3 can be written.
    fn dynamic_block(lit: &[u8], dist: &[u8], data: impl FnOnce(&mut BitSink)) -> Vec<u8> {
        let mut lit = lit.to_vec();
        lit.resize(lit.len().max(257), 0);
        let mut dist = dist.to_vec();
        dist.resize(dist.len().max(1), 0);
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put((lit.len() - 257) as u32, 5);
        out.put((dist.len() - 1) as u32, 5);
        out.put(18 - 4, 4);
        for &symbol in &CODE_LENGTH_ORDER[..18] {
            out.put(if symbol <= 3 { 2 } else { 0 }, 3);
        }
        for &length in lit.iter().chain(&dist) {
            huffman(&mut out, u32::from(length), 2);
        }
        data(&mut out);
        out.align();
        out.bytes
    }

    #[test]
    fn dynamic_table_validation() {
        let eob = |lit: &mut [u8]| lit[END_OF_BLOCK] = 1;
        // Missing end-of-block code.
        let mut lit = vec![0u8; 257];
        lit[0] = 1;
        lit[1] = 1;
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Three one-bit codes are over-subscribed.
        let mut lit = vec![0u8; 257];
        lit[0] = 1;
        lit[1] = 1;
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Three two-bit codes leave a quarter of the space unused.
        let mut lit = vec![0u8; 257];
        lit[0] = 2;
        lit[1] = 2;
        lit[END_OF_BLOCK] = 2;
        let stream = dynamic_block(&lit, &[0], |_| {});
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
        // Complete literal code: 'a' and end-of-block, one bit each.
        let mut lit = vec![0u8; 257];
        lit[usize::from(b'a')] = 1;
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |out| {
            out.put(0, 1); // 'a'
            out.put(0, 1); // 'a'
            out.put(1, 1); // end-of-block
        });
        assert_eq!(inflate(&stream, LIMIT).unwrap(), b"aa");
        // A literal code of only the end-of-block symbol is accepted, as zlib
        // does for a lone one-bit code.
        let mut lit = vec![0u8; 257];
        eob(&mut lit);
        let stream = dynamic_block(&lit, &[0], |out| out.put(0, 1));
        assert_eq!(inflate(&stream, LIMIT).unwrap(), b"");
        // A reference with an empty distance code cannot be decoded.
        let mut lit = vec![0u8; 258];
        lit[usize::from(b'a')] = 1;
        lit[257] = 1;
        let stream = dynamic_block(&lit, &[0], |out| {
            out.put(0, 1); // 'a'
            out.put(1, 1); // length symbol 257
        });
        assert_eq!(inflate(&stream, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn dynamic_header_field_limits() {
        // HLIT = 31 would mean 288 literal/length codes.
        assert_eq!(
            inflate(&[0xfd, 0xff, 0xff, 0xff], LIMIT),
            Err(CompressError::Corrupt)
        );
        // First code-length symbol is a repeat of the previous length, but
        // there is none.
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put(0, 5);
        out.put(0, 5);
        out.put(0, 4);
        // Order 16, 17, 18, 0: symbols 16 and 0 get one bit each.
        for length in [1, 0, 0, 1] {
            out.put(length, 3);
        }
        huffman(&mut out, 1, 1); // symbol 16
        out.put(0, 2);
        out.align();
        assert_eq!(inflate(&out.bytes, LIMIT), Err(CompressError::Corrupt));
        // Incomplete code-length code (one symbol only).
        let mut out = sink();
        out.put(1, 1);
        out.put(2, 2);
        out.put(0, 5);
        out.put(0, 5);
        out.put(0, 4);
        for length in [1, 0, 0, 0] {
            out.put(length, 3);
        }
        out.put(0, 8);
        out.align();
        assert_eq!(inflate(&out.bytes, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn zlib_header_checks() {
        let good = zlib_compress(b"payload payload payload", 6).unwrap();
        assert_eq!(
            zlib_decompress(&good, LIMIT).unwrap(),
            b"payload payload payload"
        );
        // Compression method 7.
        let mut bad = good.clone();
        bad[0] = 0x77;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // Window size above 32 KiB.
        let mut bad = good.clone();
        bad[0] = 0x88;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // FCHECK wrong.
        let mut bad = good.clone();
        bad[1] ^= 1;
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        // Adler-32 wrong.
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(
            zlib_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Bytes after the trailer.
        let mut bad = good;
        bad.push(0);
        assert_eq!(zlib_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
    }

    #[test]
    fn gzip_header_fields_round_trip() {
        let header = GzipHeader {
            modified: 0x6000_0000,
            os: 3,
            extra_flags: 0,
            extra: Some(vec![b'A', b'b', 2, 0, 9, 9]),
            name: Some(b"report.txt".to_vec()),
            comment: Some(b"made by a test".to_vec()),
            header_crc: true,
            text: true,
        };
        let data = words(61, 5000);
        let packed = gzip_compress(&data, 9, &header).unwrap();
        assert_eq!(&packed[..4], &[0x1f, 0x8b, 8, 0x1f]);
        assert_eq!(packed[8], 2, "XFL for the best level");
        let members = gzip_members(&packed, LIMIT).unwrap();
        assert_eq!(members.len(), 1);
        let parsed = &members[0].0;
        assert_eq!(parsed.modified, header.modified);
        assert_eq!(parsed.os, 3);
        assert_eq!(parsed.extra, header.extra);
        assert_eq!(parsed.name, header.name);
        assert_eq!(parsed.comment, header.comment);
        assert!(parsed.header_crc && parsed.text);
        assert_eq!(members[0].1, data);
        // A damaged header checksum is caught.
        let name_end = 10 + 2 + 6 + 11 + 15;
        let mut bad = packed.clone();
        bad[name_end] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Name and comment may not contain NUL.
        let nul = GzipHeader {
            name: Some(b"a\0b".to_vec()),
            ..GzipHeader::default()
        };
        assert!(gzip_compress(b"x", 6, &nul).is_err());
    }

    #[test]
    fn gzip_members_padding_and_errors() {
        let one = gzip_compress(b"first member ", 6, &GzipHeader::default()).unwrap();
        let named = GzipHeader {
            name: Some(b"two".to_vec()),
            ..GzipHeader::default()
        };
        let two = gzip_compress(b"second member", 1, &named).unwrap();
        let mut both = one.clone();
        both.extend_from_slice(&two);
        assert_eq!(
            gzip_decompress(&both, LIMIT).unwrap(),
            b"first member second member"
        );
        let members = gzip_members(&both, LIMIT).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].1, b"first member ");
        assert_eq!(members[1].1, b"second member");
        assert_eq!(members[1].0.name.as_deref(), Some(&b"two"[..]));
        // Zero padding after the last member is tolerated (tape blocks).
        let mut padded = both.clone();
        padded.extend_from_slice(&[0; 17]);
        assert_eq!(
            gzip_decompress(&padded, LIMIT).unwrap(),
            b"first member second member"
        );
        // Other trailing bytes are not.
        let mut junk = both.clone();
        junk.extend_from_slice(b"junk");
        assert_eq!(gzip_decompress(&junk, LIMIT), Err(CompressError::Corrupt));
        // A member cut short.
        let mut cut = both.clone();
        cut.truncate(one.len() + 5);
        assert_eq!(gzip_decompress(&cut, LIMIT), Err(CompressError::Truncated));
        // Wrong CRC and wrong ISIZE.
        let mut bad = one.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        let mut bad = one.clone();
        bad[n - 1] ^= 1;
        assert_eq!(
            gzip_decompress(&bad, LIMIT),
            Err(CompressError::CrcMismatch)
        );
        // Wrong magic, wrong method, reserved flag bits.
        let mut bad = one.clone();
        bad[1] = 0x8c;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        let mut bad = one.clone();
        bad[2] = 7;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        let mut bad = one;
        bad[3] |= 0x20;
        assert_eq!(gzip_decompress(&bad, LIMIT), Err(CompressError::Corrupt));
        assert_eq!(gzip_decompress(&[], LIMIT), Err(CompressError::Truncated));
    }

    #[test]
    fn deflater_rejects_misuse() {
        let mut deflater = Deflater::new(6, Container::Raw).unwrap();
        let mut out = Vec::new();
        deflater.write(b"x", &mut out).unwrap();
        assert!(deflater.with_dictionary(b"late").is_err());
        let gzip = Deflater::new(6, Container::Gzip).unwrap();
        assert!(gzip.with_dictionary(b"dict").is_err());
        let raw = Deflater::new(6, Container::Raw).unwrap();
        assert!(raw.with_gzip_header(GzipHeader::default()).is_err());
    }

    #[test]
    fn dynamic_sizes_stay_close_to_the_reference() {
        // Python's zlib at level 9 packs the 684-byte word list into 152
        // bytes. Ours need not match, but must be in the same ballpark.
        let text = dynamic_plaintext();
        let packed = deflate(&text, 9).unwrap();
        assert!(packed.len() <= 170, "{}", packed.len());
        assert_eq!(inflate(&packed, LIMIT).unwrap(), text);
    }
