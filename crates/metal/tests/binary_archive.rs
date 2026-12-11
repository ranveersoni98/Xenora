// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use xenora_metal::NativeCompute;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp test directory");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

const XOR_KERNEL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void xor_words(device const uint *input [[buffer(0)]],
                      device uint *output [[buffer(1)]],
                      uint index [[thread_position_in_grid]]) {
    output[index] = input[index] ^ 0xA5A55A5Au;
}
"#;

#[test]
fn persistent_binary_archive_roundtrips_and_executes_identical_compute() {
    let dir = TempDir::new("xenora-bin-archive");
    let archive_path = dir.path.join("compute.metallib");
    let inputs = [0x1122_3344u32, 0xdead_beef, 0x0000_0000, 0xffff_ffff];
    let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0xa5a5_5a5a).collect();

    // First context: create empty archive, compile + run kernel, serialize atomically to disk.
    let writer_ctx = NativeCompute::new().expect("Metal context should open");
    let archive = writer_ctx
        .create_binary_archive(Some(&archive_path))
        .expect("create empty binary archive");
    writer_ctx
        .attach_binary_archive(archive)
        .expect("attach empty archive");

    let first_out = writer_ctx
        .run_words(XOR_KERNEL, "xor_words", &inputs)
        .expect("run compute pipeline with empty binary archive");
    assert_eq!(first_out.as_slice(), expected.as_slice());

    let writer_stats = writer_ctx
        .binary_archive_stats()
        .expect("archive stats present");
    assert!(!writer_stats.opened_existing);
    assert_eq!(writer_stats.archive_lookups, 1);
    assert_eq!(writer_stats.recorded_functions, 1);

    let saved_bytes = writer_ctx
        .save_binary_archive(&archive_path)
        .expect("save archive cleanly")
        .expect("attached archive reports byte count");
    assert!(saved_bytes > 0);
    assert!(archive_path.is_file());

    // Second cold context: open persisted archive from disk and run the same kernel.
    let reader_ctx = NativeCompute::new().expect("second Metal context should open");
    let reopened = reader_ctx
        .open_binary_archive(&archive_path)
        .expect("reopen persisted binary archive");
    reader_ctx
        .attach_binary_archive(reopened)
        .expect("attach reopened archive");

    let second_out = reader_ctx
        .run_words(XOR_KERNEL, "xor_words", &inputs)
        .expect("run compute pipeline using reopened archive");
    assert_eq!(second_out.as_slice(), expected.as_slice());

    let reader_stats = reader_ctx
        .binary_archive_stats()
        .expect("reopened archive stats present");
    assert!(reader_stats.opened_existing);
    assert_eq!(reader_stats.archive_lookups, 1);
}

const XOR_KERNEL_2: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void xor_words_2(device const uint *input [[buffer(0)]],
                        device uint *output [[buffer(1)]],
                        uint index [[thread_position_in_grid]]) {
    output[index] = input[index] ^ 0x5A5A5A5Au;
}
"#;

#[test]
fn repeated_saves_replace_attached_archive_and_stay_usable() {
    // Serialize-once regression: after every successful save the attached
    // archive must be a reopened copy (never the same object serialized
    // twice), and harvesting into the replacement plus a second save must
    // keep working with identical results.
    let dir = TempDir::new("xenora-bin-archive-twice-saved");
    let archive_path = dir.path.join("compute.metallib");
    let inputs = [0x1122_3344u32, 0xdead_beef];
    let expected_1: Vec<u32> = inputs.iter().map(|v| v ^ 0xa5a5_5a5a).collect();
    let expected_2: Vec<u32> = inputs.iter().map(|v| v ^ 0x5a5a_5a5a).collect();

    let ctx = NativeCompute::new().expect("Metal context should open");
    let archive = ctx
        .create_binary_archive(Some(&archive_path))
        .expect("create empty binary archive");
    ctx.attach_binary_archive(archive)
        .expect("attach empty archive");

    assert_eq!(
        ctx.run_words(XOR_KERNEL, "xor_words", &inputs)
            .expect("first run")
            .as_slice(),
        expected_1.as_slice()
    );
    let saved = ctx
        .save_binary_archive(&archive_path)
        .expect("first save")
        .expect("attached archive reports byte count");
    assert!(saved > 0);

    // The attached archive is now the reopened copy (opened from disk),
    // while reported telemetry stays monotonic across the replacement:
    // the outgoing object's counters are banked in a per-shard base.
    let stats = ctx.binary_archive_stats().expect("stats after first save");
    assert!(stats.opened_existing);
    assert_eq!(stats.recorded_functions, 1);
    assert_eq!(stats.save_count, 1);

    // Harvest a second, distinct kernel into the replacement archive and
    // save again: this is the second serialize in the session, now of a
    // fresh object rather than the already-serialized first one.
    assert_eq!(
        ctx.run_words(XOR_KERNEL_2, "xor_words_2", &inputs)
            .expect("second run after replacement")
            .as_slice(),
        expected_2.as_slice()
    );
    assert_eq!(
        ctx.binary_archive_stats()
            .expect("stats after second run")
            .recorded_functions,
        2
    );
    let saved_again = ctx
        .save_binary_archive(&archive_path)
        .expect("second save")
        .expect("attached archive reports byte count");
    assert!(saved_again > 0);

    // A cold context reopening the twice-saved file runs both kernels
    // with identical results.
    let reader_ctx = NativeCompute::new().expect("second Metal context should open");
    let reopened = reader_ctx
        .open_binary_archive(&archive_path)
        .expect("reopen twice-saved archive");
    reader_ctx
        .attach_binary_archive(reopened)
        .expect("attach reopened");
    assert_eq!(
        reader_ctx
            .run_words(XOR_KERNEL, "xor_words", &inputs)
            .expect("cold first kernel")
            .as_slice(),
        expected_1.as_slice()
    );
    assert_eq!(
        reader_ctx
            .run_words(XOR_KERNEL_2, "xor_words_2", &inputs)
            .expect("cold second kernel")
            .as_slice(),
        expected_2.as_slice()
    );
}

#[test]
fn plural_shard_saves_replace_every_shard() {
    let dir = TempDir::new("xenora-bin-archive-plural");
    let paths = [
        dir.path.join("shard-00.metallib"),
        dir.path.join("shard-01.metallib"),
    ];
    let inputs = [7u32, 8, 9];
    let expected: Vec<u32> = inputs.iter().map(|v| v ^ 0xa5a5_5a5a).collect();

    let ctx = NativeCompute::new().expect("Metal context should open");
    ctx.attach_binary_archives_from_paths(&paths)
        .expect("attach shards from paths");
    assert_eq!(
        ctx.run_words(XOR_KERNEL, "xor_words", &inputs)
            .expect("run with shards")
            .as_slice(),
        expected.as_slice()
    );

    for _ in 0..2 {
        let saved = ctx.save_binary_archives(&paths).expect("plural save");
        assert_eq!(saved.len(), paths.len());
        assert!(saved.iter().all(|bytes| *bytes > 0));
        let stats = ctx.binary_archives_stats();
        assert_eq!(stats.len(), paths.len());
        assert!(stats.iter().all(|stats| stats.opened_existing));
    }
}

#[test]
fn rejects_symlinks_directories_missing_and_corrupt_archives() {
    let dir = TempDir::new("xenora-bin-archive-hygiene");
    let ctx = NativeCompute::new().expect("Metal context should open");

    // Empty path or missing existing file fails cleanly.
    assert!(ctx.open_binary_archive(std::path::Path::new("")).is_err());
    assert!(
        ctx.open_binary_archive(&dir.path.join("missing.metallib"))
            .is_err()
    );

    // Directory path is refused.
    assert!(ctx.open_binary_archive(&dir.path).is_err());
    assert!(ctx.create_binary_archive(Some(&dir.path)).is_err());

    // Symlink target is refused both on open and save.
    let real_target = dir.path.join("real.metallib");
    fs::write(&real_target, b"not a valid archive").expect("write target");
    let symlink_path = dir.path.join("link.metallib");
    symlink(&real_target, &symlink_path).expect("create symlink");
    assert!(ctx.open_binary_archive(&symlink_path).is_err());
    assert!(ctx.create_binary_archive(Some(&symlink_path)).is_err());

    let archive = ctx.create_binary_archive(None).expect("in-memory archive");
    ctx.attach_binary_archive(archive).expect("attach");
    assert!(ctx.save_binary_archive(&symlink_path).is_err());

    // Corrupt regular file fails explicitly when opened.
    assert!(ctx.open_binary_archive(&real_target).is_err());
}
