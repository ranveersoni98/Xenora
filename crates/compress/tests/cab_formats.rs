// SPDX-License-Identifier: GPL-3.0-or-later
//! Cabinet builder and parser tests, including LZX folders and a live
//! cross-check against libarchive.
//!
//! The LZX streams come from the test-only encoder in
//! `support/lzx_encoder.rs`. libarchive (`bsdtar`) is an independent
//! implementation of the cabinet format and of LZX and MSZIP decoding; the
//! `#[ignore]`d `live_libarchive_reads_our_cabinets` test asks it to extract
//! every cabinet built here and compares the bytes. Agreement with libarchive
//! is not agreement with Windows or Xbox software.

#[path = "support/lzx_encoder.rs"]
mod lzx_encoder;
#[path = "support/samples.rs"]
mod samples;

use std::path::PathBuf;
use std::process::Command;

use lzx_encoder::{Kind, Options, encode};
use samples::{code, noise, text};
use xenora_compress::cab::{
    self, ATTR_ARCHIVE, ATTR_NAME_IS_UTF, CabBuilder, CfData, Compression, FileMeta, TYPE_LZX,
};

fn meta() -> FileMeta {
    FileMeta {
        attributes: ATTR_ARCHIVE,
        date: ((2026 - 1980) << 9) | (12 << 5) | 9,
        time: (13 << 11) | (30 << 5) | (20 / 2),
    }
}

/// The files every cabinet in this test holds, in folder order.
fn sample_files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("readme.txt", text(1, 3000)),
        ("big.txt", text(2, 90_000)),
        ("code.bin", code(3, 70_000)),
        ("noise.dat", noise(4, 9000)),
        ("empty.txt", Vec::new()),
        ("dir\\ünï-名前.txt", text(5, 500)),
    ]
}

fn plain_cabinet(
    compression: Compression,
    folders: &[&[usize]],
) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let files = sample_files();
    let mut builder = CabBuilder::new(0x1234);
    let mut expected = Vec::new();
    for group in folders {
        let folder = builder.add_folder(compression);
        for &index in *group {
            let (name, data) = &files[index];
            builder.add_file(folder, name, data, meta()).unwrap();
            expected.push((name.to_string(), data.clone()));
        }
    }
    (builder.finish().unwrap(), expected)
}

fn lzx_cabinet(options: &Options, folders: &[&[usize]]) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let files = sample_files();
    let mut builder = CabBuilder::new(0x4321);
    let mut expected = Vec::new();
    for group in folders {
        let mut stream = Vec::new();
        let mut entries = Vec::new();
        for &index in *group {
            let (name, data) = &files[index];
            stream.extend_from_slice(data);
            entries.push((*name, data.len() as u32, meta()));
            expected.push((name.to_string(), data.clone()));
        }
        let mut options = options.clone();
        if options.blocks.is_empty() {
            options.blocks = vec![(Kind::Verbatim, stream.len())];
        }
        let encoded = encode(&stream, &options);
        let blocks = encoded
            .payloads()
            .into_iter()
            .zip(&encoded.frame_sizes)
            .map(|(payload, &size)| CfData {
                payload: payload.to_vec(),
                uncompressed: size as u16,
            })
            .collect();
        let type_word = TYPE_LZX | (options.window_bits as u16) << 8;
        builder
            .add_precompressed_folder(type_word, blocks, &entries)
            .unwrap();
    }
    (builder.finish().unwrap(), expected)
}

fn check(cabinet: &[u8], expected: &[(String, Vec<u8>)]) {
    let parsed = cab::parse(cabinet).unwrap();
    assert_eq!(parsed.files.len(), expected.len());
    for (name, data) in expected {
        let extracted = parsed.extract(name).unwrap();
        assert!(extracted == *data, "{name} differs");
    }
}

#[test]
fn uncompressed_and_mszip_cabinets_round_trip() {
    for compression in [Compression::None, Compression::MsZip] {
        for folders in [
            vec![&[0usize, 1, 2, 3, 4, 5][..]],
            vec![&[1usize][..], &[2, 3][..], &[0, 4, 5][..]],
            vec![&[5usize, 0][..]],
        ] {
            let (cabinet, expected) = plain_cabinet(compression, &folders);
            check(&cabinet, &expected);
        }
    }
}

#[test]
fn builder_records_names_attributes_and_offsets() {
    let (cabinet, _) = plain_cabinet(Compression::None, &[&[0, 1, 5]]);
    let parsed = cab::parse(&cabinet).unwrap();
    assert_eq!(parsed.set_id, 0x1234);
    assert_eq!(parsed.cabinet_index, 0);
    assert_eq!(parsed.folder_count, 1);
    assert_eq!(parsed.file_count, 3);
    let readme = &parsed.files[0];
    assert_eq!((readme.size, readme.folder_offset), (3000, 0));
    assert_eq!(readme.attributes, ATTR_ARCHIVE);
    let big = &parsed.files[1];
    assert_eq!((big.size, big.folder_offset), (90_000, 3000));
    let utf = &parsed.files[2];
    assert_eq!(utf.name, "dir\\ünï-名前.txt");
    assert_eq!(utf.attributes, ATTR_ARCHIVE | ATTR_NAME_IS_UTF);
    assert_eq!(utf.folder_offset, 93_000);
    assert_eq!(parsed.compression_of("big.txt"), Some(0));
}

#[test]
fn mszip_blocks_use_the_previous_window_and_compress() {
    // Repeats at a distance below 32 KiB across a block boundary only compress
    // if each block really sees the previous block as its dictionary.
    let unit = noise(20, 20_000);
    let mut data = unit.clone();
    data.extend_from_slice(&unit);
    data.extend_from_slice(&unit);
    let mut builder = CabBuilder::new(1);
    let folder = builder.add_folder(Compression::MsZip);
    builder.add_file(folder, "r.bin", &data, meta()).unwrap();
    let cabinet = builder.finish().unwrap();
    assert!(
        cabinet.len() < 20_000 + 1500,
        "{} bytes for three copies of 20000",
        cabinet.len()
    );
    assert!(cab::parse(&cabinet).unwrap().extract("r.bin").unwrap() == data);
}

#[test]
fn lzx_cabinets_decode_for_every_window_size() {
    for window_bits in 15..=21u32 {
        let (cabinet, expected) = lzx_cabinet(&Options::new(window_bits), &[&[0, 1, 2, 3, 4, 5]]);
        check(&cabinet, &expected);
        let parsed = cab::parse(&cabinet).unwrap();
        assert_eq!(
            parsed.compression_of("big.txt"),
            Some(0x0003 | (window_bits as u16) << 8)
        );
    }
}

#[test]
fn lzx_cabinets_with_e8_aligned_and_stored_blocks() {
    let total: usize = sample_files().iter().map(|f| f.1.len()).sum();
    let mut options = Options::new(18);
    options.e8_size = Some(total as u32);
    options.blocks = vec![
        (Kind::Aligned, 50_001),
        (Kind::Stored, 4001),
        (Kind::Verbatim, total - 54_002),
    ];
    let (cabinet, expected) = lzx_cabinet(&options, &[&[0, 1, 2, 3, 4, 5]]);
    check(&cabinet, &expected);
}

#[test]
fn lzx_and_other_folders_can_share_a_cabinet() {
    // Folder 0: LZX; folder 1: built from plain data below.
    let files = sample_files();
    let lzx_stream: Vec<u8> = [&files[1].1[..], &files[2].1[..]].concat();
    let mut options = Options::new(16);
    options.blocks = vec![(Kind::Verbatim, lzx_stream.len())];
    let encoded = encode(&lzx_stream, &options);
    let blocks = encoded
        .payloads()
        .into_iter()
        .zip(&encoded.frame_sizes)
        .map(|(payload, &size)| CfData {
            payload: payload.to_vec(),
            uncompressed: size as u16,
        })
        .collect();
    let mut builder = CabBuilder::new(7);
    builder
        .add_precompressed_folder(
            TYPE_LZX | 16 << 8,
            blocks,
            &[("big.txt", 90_000, meta()), ("code.bin", 70_000, meta())],
        )
        .unwrap();
    let folder = builder.add_folder(Compression::MsZip);
    builder
        .add_file(folder, "readme.txt", &files[0].1, meta())
        .unwrap();
    let parsed = cab::parse(&builder.finish().unwrap()).unwrap();
    assert!(parsed.extract("code.bin").unwrap() == files[2].1);
    assert!(parsed.extract("readme.txt").unwrap() == files[0].1);
}

#[test]
fn quantum_and_unknown_folders_fail_explicitly() {
    for type_word in [2u16, 4, 0x0f] {
        let mut builder = CabBuilder::new(1);
        builder
            .add_precompressed_folder(
                type_word,
                vec![CfData {
                    payload: vec![1, 2, 3, 4],
                    uncompressed: 4,
                }],
                &[("a", 4, meta())],
            )
            .unwrap();
        let parsed = cab::parse(&builder.finish().unwrap()).unwrap();
        assert!(parsed.extract("a").is_err());
    }
}

#[test]
fn corrupt_lzx_folders_fail_without_panicking() {
    let (cabinet, _) = lzx_cabinet(&Options::new(16), &[&[0, 1, 2]]);
    let parsed = cab::parse(&cabinet).unwrap();
    assert!(parsed.extract("big.txt").is_ok());
    // Damage the payload but keep each CFDATA checksum valid by rebuilding
    // the cabinet from damaged blocks.
    let files = sample_files();
    let stream: Vec<u8> = files[..3].iter().flat_map(|f| f.1.clone()).collect();
    let encoded = encode(&stream, &Options::new(16));
    let mut state = 17u32;
    for _ in 0..40 {
        let mut payloads: Vec<Vec<u8>> = encoded.payloads().iter().map(|p| p.to_vec()).collect();
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let which = (state >> 8) as usize % payloads.len();
        let at = (state >> 4) as usize % payloads[which].len();
        payloads[which][at] ^= 1 << (state & 7);
        let blocks = payloads
            .into_iter()
            .zip(&encoded.frame_sizes)
            .map(|(payload, &size)| CfData {
                payload,
                uncompressed: size as u16,
            })
            .collect();
        let mut builder = CabBuilder::new(1);
        builder
            .add_precompressed_folder(
                TYPE_LZX | 16 << 8,
                blocks,
                &[("a", stream.len() as u32, meta())],
            )
            .unwrap();
        let parsed = cab::parse(&builder.finish().unwrap()).unwrap();
        let _ = parsed.extract("a");
    }
}

#[test]
fn builder_rejects_what_the_parser_would_not_read() {
    let mut builder = CabBuilder::new(1);
    assert!(builder.finish().is_err(), "no folders");
    let folder = builder.add_folder(Compression::None);
    assert!(builder.add_file(folder, "", b"x", meta()).is_err());
    assert!(builder.add_file(folder, "a\nb", b"x", meta()).is_err());
    assert!(
        builder
            .add_file(folder, &"n".repeat(256), b"x", meta())
            .is_err()
    );
    assert!(builder.add_file(folder + 1, "a", b"x", meta()).is_err());
    assert!(builder.finish().is_err(), "a folder without data");
    builder.add_file(folder, "empty", b"", meta()).unwrap();
    assert!(builder.finish().is_err(), "a folder of only empty files");
    builder.add_file(folder, "a", b"x", meta()).unwrap();
    assert!(builder.finish().is_ok());

    let mut many = CabBuilder::new(1);
    let folder = many.add_folder(Compression::None);
    for index in 0..1025 {
        many.add_file(folder, &format!("f{index}"), b"x", meta())
            .unwrap();
    }
    assert!(many.finish().is_err(), "more files than the parser reads");
}

// ---------------------------------------------------------------------------
// libarchive cross-check
// ---------------------------------------------------------------------------

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xenora-cab-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn collect_files(dir: &std::path::Path, found: &mut Vec<Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, found);
        } else if path.file_name().is_some_and(|n| n != "test.cab") {
            found.push(std::fs::read(&path).unwrap());
        }
    }
}

/// Have libarchive extract the whole `cabinet` and compare what it wrote with
/// `expected`. File names are not compared: libarchive rewrites `\` to `/` and
/// normalizes Unicode, and the parser tests cover names. Fails (rather than
/// skips) when `bsdtar` cannot be run.
///
/// The whole archive is extracted on purpose. Asking libarchive for a single
/// name makes it stop partway through the last CFDATA block that precedes the
/// next entry and then report a checksum error for a block it only partly
/// summed; that is a libarchive behaviour, and the checksum it complains about
/// matches an independent computation over the full block.
fn libarchive_extracts(label: &str, cabinet: &[u8], expected: &[(String, Vec<u8>)]) {
    let dir = scratch_dir(label);
    std::fs::write(dir.join("test.cab"), cabinet).unwrap();
    let output = Command::new("bsdtar")
        .arg("-xf")
        .arg(dir.join("test.cab"))
        .arg("-C")
        .arg(&dir)
        .output()
        .expect("bsdtar must be installed to run the live oracle");
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{label}: bsdtar failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut found = Vec::new();
    collect_files(&dir, &mut found);
    let mut wanted: Vec<Vec<u8>> = expected.iter().map(|(_, data)| data.clone()).collect();
    found.sort();
    wanted.sort();
    assert_eq!(found.len(), wanted.len(), "{label}: file count");
    assert!(
        found == wanted,
        "{label}: libarchive extracted different bytes"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "needs bsdtar (libarchive); run with --ignored"]
fn live_libarchive_reads_our_cabinets() {
    for compression in [Compression::None, Compression::MsZip] {
        for (index, folders) in [
            vec![&[0usize, 1, 2, 3, 4, 5][..]],
            vec![&[1usize][..], &[2, 3][..], &[0, 4, 5][..]],
        ]
        .iter()
        .enumerate()
        {
            let (cabinet, expected) = plain_cabinet(compression, folders);
            libarchive_extracts(&format!("{compression:?}-{index}"), &cabinet, &expected);
        }
    }
    let total: usize = sample_files().iter().map(|f| f.1.len()).sum();
    for window_bits in 15..=21u32 {
        let (cabinet, expected) = lzx_cabinet(&Options::new(window_bits), &[&[0, 1, 2, 3, 4, 5]]);
        libarchive_extracts(&format!("lzx-{window_bits}"), &cabinet, &expected);
    }
    let mut options = Options::new(18);
    options.e8_size = Some(total as u32);
    options.blocks = vec![
        (Kind::Aligned, 50_001),
        (Kind::Stored, 4001),
        (Kind::Verbatim, total - 54_002),
    ];
    let (cabinet, expected) = lzx_cabinet(&options, &[&[0, 1, 2, 3, 4, 5]]);
    libarchive_extracts("lzx-mixed-e8", &cabinet, &expected);
    let (cabinet, expected) = lzx_cabinet(&Options::new(16), &[&[1], &[2, 3], &[0, 4, 5]]);
    libarchive_extracts("lzx-three-folders", &cabinet, &expected);

    // Negative control: a damaged LZX stream (valid CFDATA checksums) must not
    // pass, or the comparison above would prove nothing.
    let files = sample_files();
    let stream: Vec<u8> = files.iter().flat_map(|f| f.1.clone()).collect();
    let encoded = encode(&stream, &Options::new(16));
    let mut payloads: Vec<Vec<u8>> = encoded.payloads().iter().map(|p| p.to_vec()).collect();
    let middle = payloads.len() / 2;
    let at = payloads[middle].len() / 2;
    payloads[middle][at] ^= 0x10;
    let blocks = payloads
        .into_iter()
        .zip(&encoded.frame_sizes)
        .map(|(payload, &size)| CfData {
            payload,
            uncompressed: size as u16,
        })
        .collect();
    let entries: Vec<(&str, u32, FileMeta)> = files
        .iter()
        .map(|(name, data)| (*name, data.len() as u32, meta()))
        .collect();
    let mut builder = CabBuilder::new(9);
    builder
        .add_precompressed_folder(TYPE_LZX | 16 << 8, blocks, &entries)
        .unwrap();
    let damaged = builder.finish().unwrap();
    let outcome = std::panic::catch_unwind(|| {
        libarchive_extracts(
            "damaged",
            &damaged,
            &files
                .iter()
                .map(|(n, d)| (n.to_string(), d.clone()))
                .collect::<Vec<_>>(),
        );
    });
    assert!(
        outcome.is_err(),
        "libarchive accepted a damaged LZX stream as intact"
    );
}
