// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use xenora_streaming::asset_file::{AssetFile, AssetReadError, MAX_ASSET_READ_BYTES};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct FixtureDirectory(PathBuf);

impl FixtureDirectory {
    fn create() -> Self {
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        for _ in 0..32 {
            let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "xenora-asset-file-test-{}-{id}",
                std::process::id()
            ));
            match builder.create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create private fixture directory: {error}"),
            }
        }
        panic!("could not create private fixture directory");
    }

    fn file(&self) -> File {
        OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(self.0.join("asset.bin"))
            .expect("open asset fixture")
    }
}

impl Drop for FixtureDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("asset.bin"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn exact_positioned_read_preserves_the_shared_seek_position() {
    let directory = FixtureDirectory::create();
    let mut file = directory.file();
    file.write_all(b"prefix\0\xff\x80payload\0suffix").unwrap();
    file.seek(SeekFrom::Start(2)).unwrap();
    let asset = AssetFile::from_file(file.try_clone().unwrap()).unwrap();

    assert_eq!(asset.len(), 23);
    assert!(!asset.is_empty());
    assert_eq!(asset.read_range(6, 11).unwrap(), b"\0\xff\x80payload\0");
    assert_eq!(asset.read_range(17, 6).unwrap(), b"suffix");
    assert_eq!(file.stream_position().unwrap(), 2);
    assert_eq!(asset.read_range(23, 0).unwrap(), Vec::<u8>::new());
}

#[test]
fn sparse_64_bit_range_reads_above_four_gibibytes() {
    let directory = FixtureDirectory::create();
    let file = directory.file();
    let offset = (1u64 << 32) + 123;
    let marker = b"\xfe\0\x80large-offset\xff";
    file.set_len(offset + marker.len() as u64 + 2).unwrap();
    file.write_all_at(marker, offset).unwrap();

    let asset = AssetFile::from_file(file).unwrap();
    assert!(asset.len() > u64::from(u32::MAX));
    assert_eq!(asset.read_range(offset, marker.len()).unwrap(), marker);

    let mut expected = vec![0; 2];
    expected.extend_from_slice(marker);
    expected.extend_from_slice(&[0; 2]);
    assert_eq!(
        asset.read_range(offset - 2, expected.len()).unwrap(),
        expected
    );
    assert_eq!(
        asset.read_range(123, marker.len()).unwrap(),
        vec![0; marker.len()]
    );
    assert_eq!(
        asset.validate_range(
            asset.len() - MAX_ASSET_READ_BYTES as u64,
            MAX_ASSET_READ_BYTES
        ),
        Ok(())
    );
}

#[test]
fn range_checks_reject_overflow_and_reads_above_budget() {
    let directory = FixtureDirectory::create();
    let file = directory.file();
    file.set_len(1024).unwrap();
    let asset = AssetFile::from_file(file).unwrap();

    for (offset, len) in [
        (1023, 2),
        (1024, 1),
        (1025, 0),
        (u64::MAX, 1),
        (u64::MAX - 1, 2),
    ] {
        assert_eq!(
            asset.validate_range(offset, len),
            Err(AssetReadError::Range)
        );
        assert_eq!(asset.read_range(offset, len), Err(AssetReadError::Range));
    }
    assert_eq!(
        asset.validate_range(0, MAX_ASSET_READ_BYTES + 1),
        Err(AssetReadError::SizeLimit)
    );
    assert_eq!(
        asset.read_range(0, MAX_ASSET_READ_BYTES + 1),
        Err(AssetReadError::SizeLimit)
    );
    assert_eq!(asset.validate_range(1024, 0), Ok(()));
}

#[test]
fn empty_and_non_regular_files_have_explicit_results() {
    let directory = FixtureDirectory::create();
    let file = directory.file();
    let asset = AssetFile::from_file(file).unwrap();
    assert_eq!(asset.len(), 0);
    assert!(asset.is_empty());
    assert_eq!(asset.read_range(0, 0).unwrap(), Vec::<u8>::new());
    assert_eq!(asset.read_range(0, 1), Err(AssetReadError::Range));
    assert!(matches!(
        AssetFile::from_file(File::open(&directory.0).unwrap()),
        Err(AssetReadError::NotRegular)
    ));
}

#[test]
fn snapshot_length_refuses_growth_and_truncated_ranges_report_eof() {
    let directory = FixtureDirectory::create();
    let mut file = directory.file();
    file.write_all(b"0123456789").unwrap();
    let asset = AssetFile::from_file(file.try_clone().unwrap()).unwrap();
    file.set_len(12).unwrap();
    assert_eq!(asset.len(), 10);
    assert_eq!(asset.read_range(10, 2), Err(AssetReadError::Range));

    file.set_len(7).unwrap();
    assert_eq!(asset.len(), 10);
    assert_eq!(asset.validate_range(5, 5), Ok(()));
    assert_eq!(
        asset.read_range(5, 5),
        Err(AssetReadError::Io(ErrorKind::UnexpectedEof))
    );
    assert_eq!(asset.read_range(4, 3).unwrap(), b"456");
}

#[test]
fn concurrent_positioned_reads_observe_distinct_ranges() {
    let directory = FixtureDirectory::create();
    let mut file = directory.file();
    let origin: Vec<u8> = (0..16384).map(|i| ((i / 17) ^ (i * 31)) as u8).collect();
    file.write_all(&origin).unwrap();
    file.seek(SeekFrom::Start(37)).unwrap();
    let asset = AssetFile::from_file(file.try_clone().unwrap()).unwrap();

    std::thread::scope(|scope| {
        for worker in 0..4 {
            let origin = &origin;
            let asset = &asset;
            scope.spawn(move || {
                let offset = 27 + worker * 3000;
                for _ in 0..16 {
                    assert_eq!(
                        asset.read_range(offset as u64, 2048).unwrap(),
                        origin[offset..offset + 2048]
                    );
                }
            });
        }
    });
    assert_eq!(file.stream_position().unwrap(), 37);
}

#[test]
fn read_range_into_reuses_a_warm_buffer() {
    let directory = FixtureDirectory::create();
    let mut file = directory.file();
    let origin: Vec<u8> = (0..8192).map(|i| (i * 7 % 251) as u8).collect();
    file.write_all(&origin).unwrap();
    let asset = AssetFile::from_file(file).unwrap();

    let mut buffer = Vec::new();
    assert_eq!(
        asset.read_range_into(0, 1024, &mut buffer).unwrap(),
        &origin[..1024]
    );
    // Dirty the tail past a shorter read: the positioned read overwrites
    // exactly its prefix, and no growth or zero-fill happens for it.
    buffer.extend_from_slice(&[0xAA; 3072]);
    let warmed = buffer.as_ptr();
    assert_eq!(
        asset.read_range_into(512, 512, &mut buffer).unwrap(),
        &origin[512..1024]
    );
    assert_eq!(
        buffer.as_ptr(),
        warmed,
        "a shorter read reallocated the buffer"
    );
    assert_eq!(buffer.len(), 4096);
    // A larger request grows once; the next equal-size read keeps it.
    assert_eq!(
        asset.read_range_into(0, 8192, &mut buffer).unwrap(),
        &origin[..]
    );
    let grown = buffer.as_ptr();
    assert_eq!(
        asset.read_range_into(0, 8192, &mut buffer).unwrap(),
        &origin[..]
    );
    assert_eq!(buffer.as_ptr(), grown);
}
