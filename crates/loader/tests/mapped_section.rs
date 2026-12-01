// SPDX-License-Identifier: GPL-3.0-or-later

//! Original tests for the isolated data backing candidate. The public Win32
//! mapping contracts motivate the cases; there are no guest virtual pointers.

#![cfg(unix)]

#[path = "../src/services/mapped_section.rs"]
mod mapped_section;

use mapped_section::{Access, CommitmentBudget, Error, Protection, Section, View};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65536;

fn bytes(view: &View, offset: u64, length: usize) -> Vec<u8> {
    let mut output = vec![0; length];
    view.read(offset, &mut output).unwrap();
    output
}

#[test]
fn large_anonymous_section_is_charged_but_only_written_pages_materialize() {
    let offset = (1u64 << 32) | 0x20000;
    let length = offset + GRANULARITY;
    let budget = CommitmentBudget::new(length);
    let section = Section::anonymous(length, Protection::ReadWrite, budget.clone()).unwrap();
    assert_eq!(section.size(), length);
    assert_eq!(budget.used(), length);
    assert_eq!(section.anonymous_pages(), 0);
    let low = section.view(0, PAGE, Access::Read).unwrap();
    let mut high = section.view(offset, 0, Access::SharedWrite).unwrap();
    let peer = section.view(offset, GRANULARITY, Access::Read).unwrap();
    assert_eq!(high.length(), GRANULARITY);
    assert_eq!(bytes(&high, PAGE - 2, 4), [0, 0, 0, 0]);
    assert_eq!(section.anonymous_pages(), 0);
    high.write(PAGE - 2, &[1, 2, 3, 4]).unwrap();
    assert_eq!(section.anonymous_pages(), 2);
    assert_eq!(bytes(&peer, PAGE - 3, 6), [0, 1, 2, 3, 4, 0]);
    assert_eq!(bytes(&low, 0, 4), [0, 0, 0, 0]);
    assert_eq!(budget.used(), length);
    drop(section);
    assert_eq!(budget.used(), length);
    drop((low, high, peer));
    assert_eq!(budget.used(), 0);
}

#[test]
fn copy_on_write_is_per_page_and_charged_for_the_whole_view() {
    let budget = CommitmentBudget::new(GRANULARITY + 3 * PAGE);
    let section = Section::anonymous(GRANULARITY, Protection::ReadWrite, budget.clone()).unwrap();
    let mut shared = section.view(0, 0, Access::SharedWrite).unwrap();
    shared.write(0, &[1, 2, 3, 4]).unwrap();
    let mut copy = section.view(0, 3 * PAGE, Access::Copy).unwrap();
    assert_eq!(budget.used(), GRANULARITY + 3 * PAGE);
    assert_eq!(copy.private_pages(), 0);
    shared.write(0, &[5, 6, 7, 8]).unwrap();
    assert_eq!(bytes(&copy, 0, 4), [5, 6, 7, 8]);
    copy.write(1, &[9]).unwrap();
    assert_eq!(copy.private_pages(), 1);
    shared.write(2, &[10]).unwrap();
    assert_eq!(bytes(&copy, 0, 4), [5, 9, 7, 8]);
    assert_eq!(bytes(&shared, 0, 4), [5, 6, 10, 8]);
    shared.write(PAGE, &[20, 21]).unwrap();
    assert_eq!(bytes(&copy, PAGE, 2), [20, 21]);
    copy.write(2 * PAGE - 1, &[30, 31]).unwrap();
    assert_eq!(copy.private_pages(), 3);
    assert_eq!(bytes(&copy, 2 * PAGE - 1, 2), [30, 31]);
    assert_eq!(bytes(&shared, 2 * PAGE - 1, 2), [0, 0]);
    assert_eq!(bytes(&copy, PAGE, 2), [20, 21]);
    copy.flush(1, 0).unwrap();
    assert_eq!(bytes(&shared, 1, 3), [6, 10, 8]);
    assert!(matches!(
        section.view(0, PAGE, Access::Copy),
        Err(Error::CommitmentLimit)
    ));
    drop(copy);
    assert_eq!(budget.used(), GRANULARITY);
    let fresh = section.view(0, 3 * PAGE, Access::Copy).unwrap();
    assert_eq!(fresh.private_pages(), 0);
    assert_eq!(bytes(&fresh, 0, 4), [5, 6, 10, 8]);
}

#[test]
fn incompatible_protections_and_invalid_ranges_have_no_effect() {
    let budget = CommitmentBudget::new(3 * GRANULARITY);
    for protection in [Protection::ReadOnly, Protection::WriteCopy] {
        let section = Section::anonymous(GRANULARITY, protection, budget.clone()).unwrap();
        assert!(matches!(
            section.view(0, PAGE, Access::SharedWrite),
            Err(Error::AccessDenied)
        ));
        let mut readonly = section.view(0, PAGE, Access::Read).unwrap();
        assert!(matches!(readonly.write(0, &[99]), Err(Error::AccessDenied)));
        let mut copy = section.view(0, PAGE, Access::Copy).unwrap();
        copy.write(0, &[77]).unwrap();
        assert_eq!(bytes(&copy, 0, 1), [77]);
        assert_eq!(bytes(&readonly, 0, 1), [0]);
    }
    assert_eq!(budget.used(), 0);
    assert!(matches!(
        Section::anonymous(0, Protection::ReadWrite, budget.clone()),
        Err(Error::InvalidSize)
    ));
    assert!(matches!(
        Section::anonymous(u64::MAX, Protection::ReadWrite, budget.clone()),
        Err(Error::CommitmentLimit)
    ));
    let section =
        Section::anonymous(GRANULARITY + PAGE, Protection::ReadWrite, budget.clone()).unwrap();
    for offset in [1, PAGE, GRANULARITY - 1, u64::MAX] {
        assert!(matches!(
            section.view(offset, PAGE, Access::Read),
            Err(Error::InvalidOffset)
        ));
    }
    assert!(matches!(
        section.view(2 * GRANULARITY, 0, Access::Read),
        Err(Error::OutOfRange)
    ));
    assert!(matches!(
        section.view(GRANULARITY, PAGE + 1, Access::Read),
        Err(Error::OutOfRange)
    ));
    assert!(matches!(
        section.view(0, u64::MAX, Access::Copy),
        Err(Error::OutOfRange)
    ));
    let mut view = section.view(GRANULARITY, 0, Access::SharedWrite).unwrap();
    assert_eq!(view.length(), PAGE);
    view.write(PAGE - 1, &[0x44]).unwrap();
    assert!(matches!(
        view.write(PAGE - 1, &[1, 2]),
        Err(Error::OutOfRange)
    ));
    let mut output = [0x55; 2];
    assert!(matches!(
        view.read(PAGE - 1, &mut output),
        Err(Error::OutOfRange)
    ));
    assert_eq!(output, [0x55; 2]);
    assert_eq!(bytes(&view, PAGE - 1, 1), [0x44]);
    assert!(matches!(view.flush(PAGE - 1, 2), Err(Error::OutOfRange)));
    assert!(matches!(view.flush(PAGE, 0), Err(Error::OutOfRange)));
    view.flush(PAGE - 1, 0).unwrap();
}

#[test]
fn budget_policy_uses_capacity_headroom_and_ceiling() {
    const GIB: u64 = 1 << 30;
    assert_eq!(
        CommitmentBudget::from_host_capacity(16 * GIB, 8 * GIB, 12 * GIB).limit(),
        8 * GIB
    );
    assert_eq!(
        CommitmentBudget::from_host_capacity(32 * GIB, 8 * GIB, 12 * GIB).limit(),
        12 * GIB
    );
    assert_eq!(
        CommitmentBudget::from_host_capacity(4 * GIB, 8 * GIB, 12 * GIB).limit(),
        0
    );
    let budget = CommitmentBudget::from_host_capacity(5 * PAGE + 12, PAGE, 8 * PAGE);
    assert_eq!(budget.limit(), 4 * PAGE);
    assert!(matches!(
        Section::anonymous(5 * PAGE, Protection::ReadWrite, budget),
        Err(Error::CommitmentLimit)
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn budget_policy_accepts_detected_native_capacity() {
    use xenora_loader::services::sysinfo::HostCapabilities;
    let physical = HostCapabilities::detect()
        .physical_memory
        .expect("detected Mac memory");
    // A 1/2 headroom and 1 GiB ceiling are explicit test configuration, not
    // the runtime's default policy. No host memory is allocated by charging.
    let budget = CommitmentBudget::from_host_capacity(physical, physical / 2, 1 << 30);
    let expected = (physical - physical / 2).min(1 << 30) & !(PAGE - 1);
    assert_eq!(budget.limit(), expected);
    assert_eq!(budget.used(), 0);
}

#[test]
fn rounded_commitment_is_recovered_after_last_view_and_budget_failure() {
    let budget = CommitmentBudget::new(4 * PAGE);
    let section = Section::anonymous(PAGE + 1, Protection::ReadWrite, budget.clone()).unwrap();
    assert_eq!(budget.used(), 2 * PAGE);
    let handle = section.clone();
    let copy = section.view(0, PAGE + 1, Access::Copy).unwrap();
    assert_eq!(budget.used(), 4 * PAGE);
    assert!(matches!(
        Section::anonymous(1, Protection::ReadWrite, budget.clone()),
        Err(Error::CommitmentLimit)
    ));
    assert!(matches!(
        section.view(0, 1, Access::Copy),
        Err(Error::CommitmentLimit)
    ));
    drop((section, handle));
    assert_eq!(budget.used(), 4 * PAGE);
    drop(copy);
    assert_eq!(budget.used(), 0);
    let recovered = Section::anonymous(4 * PAGE, Protection::ReadWrite, budget.clone()).unwrap();
    assert_eq!(recovered.anonymous_pages(), 0);
    assert_eq!(budget.used(), 4 * PAGE);
    drop(recovered);
    assert_eq!(budget.used(), 0);
}

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> (Self, File) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("xenora-mapped-section-{}-{id}", std::process::id()));
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (Self(path), file)
    }

    fn reopen(&self) -> File {
        File::open(&self.0).unwrap()
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn file_views_share_data_and_persist_only_shared_writes() {
    use std::io::{Seek, SeekFrom};
    let (temp, file) = TempFile::new();
    let mut cursor = file.try_clone().unwrap();
    cursor.seek(SeekFrom::Start(7)).unwrap();
    let budget = CommitmentBudget::new(8 * PAGE);
    file.write_all_at(&[11, 12, 13, 14], 0).unwrap();
    let section = Section::file(
        file,
        GRANULARITY + 2 * PAGE,
        Protection::ReadWrite,
        budget.clone(),
    )
    .unwrap();
    assert_eq!(section.size(), GRANULARITY + 2 * PAGE);
    assert_eq!(budget.used(), 0);
    let first = section.view(0, 4, Access::Read).unwrap();
    assert_eq!(bytes(&first, 0, 4), [11, 12, 13, 14]);
    let mut shared = section.view(GRANULARITY, 0, Access::SharedWrite).unwrap();
    assert_eq!(shared.length(), 2 * PAGE);
    // Newly extended bytes are zero on the native filesystem used here.
    assert_eq!(bytes(&shared, 0, 4), [0, 0, 0, 0]);
    shared.write(0, &[21, 22, 23, 24]).unwrap();
    let mut copy = section.view(GRANULARITY, PAGE, Access::Copy).unwrap();
    assert_eq!(bytes(&copy, 0, 4), [21, 22, 23, 24]);
    copy.write(0, &[100]).unwrap();
    shared.write(1, &[25]).unwrap();
    assert_eq!(bytes(&copy, 0, 4), [100, 22, 23, 24]);
    assert_eq!(bytes(&shared, 0, 4), [21, 25, 23, 24]);
    shared.flush(1, 0).unwrap();
    section
        .view(GRANULARITY, PAGE, Access::Read)
        .unwrap()
        .flush(0, 0)
        .unwrap();
    copy.flush(0, 0).unwrap();
    assert_eq!(cursor.stream_position().unwrap(), 7);
    drop((section, first, shared, copy));
    assert_eq!(budget.used(), 0);
    let reopened = temp.reopen();
    assert_eq!(reopened.metadata().unwrap().len(), GRANULARITY + 2 * PAGE);
    let mut output = [0; 4];
    reopened.read_exact_at(&mut output, GRANULARITY).unwrap();
    assert_eq!(output, [21, 25, 23, 24]);
    reopened.read_exact_at(&mut output, 0).unwrap();
    assert_eq!(output, [11, 12, 13, 14]);
}

#[cfg(target_os = "macos")]
#[test]
fn sparse_file_preserves_offsets_above_four_gibibytes() {
    let (temp, file) = TempFile::new();
    let budget = CommitmentBudget::new(2 * PAGE);
    let offset = 0x1_0001_0000;
    // Verify sparse extension at a bounded size before the large logical file.
    file.set_len(8 * 1024 * 1024).unwrap();
    assert!(file.metadata().unwrap().blocks() * 512 < 1024 * 1024);
    let section =
        Section::file(file, offset + PAGE, Protection::ReadWrite, budget.clone()).unwrap();
    // APFS sparse length is logical; this witness must not occupy GiB of disk.
    assert!(temp.reopen().metadata().unwrap().blocks() * 512 < 1024 * 1024);
    let mut view = section.view(offset, 0, Access::SharedWrite).unwrap();
    view.write(3, &[9, 8, 7]).unwrap();
    assert_eq!(bytes(&view, 0, 6), [0, 0, 0, 9, 8, 7]);
    view.flush(0, 0).unwrap();
    drop((section, view));
    let reopened = temp.reopen();
    assert!(reopened.metadata().unwrap().blocks() * 512 < 1024 * 1024);
    let mut output = [0; 3];
    reopened.read_exact_at(&mut output, offset + 3).unwrap();
    assert_eq!(output, [9, 8, 7]);
    reopened.read_exact_at(&mut output, 3).unwrap();
    assert_eq!(output, [0, 0, 0]);
    assert_eq!(budget.used(), 0);
}

#[test]
fn last_partial_file_page_can_be_copied_and_isolated() {
    let (_temp, file) = TempFile::new();
    file.write_all_at(&[0x12], PAGE).unwrap();
    let budget = CommitmentBudget::new(2 * PAGE);
    let section = Section::file(file, 0, Protection::ReadWrite, budget.clone()).unwrap();
    let mut copy = section.view(0, 0, Access::Copy).unwrap();
    assert_eq!(copy.length(), PAGE + 1);
    assert_eq!(budget.used(), 2 * PAGE);
    copy.write(PAGE, &[0x34]).unwrap();
    assert_eq!(copy.private_pages(), 1);
    assert_eq!(bytes(&copy, PAGE, 1), [0x34]);
    assert!(matches!(copy.write(PAGE, &[1, 2]), Err(Error::OutOfRange)));
    assert_eq!(
        bytes(&section.view(0, 0, Access::Read).unwrap(), PAGE, 1),
        [0x12]
    );
}

#[test]
fn file_creation_validates_capability_and_reports_io_failure() {
    let (temp, file) = TempFile::new();
    let budget = CommitmentBudget::new(4 * PAGE);
    assert!(matches!(
        Section::file(temp.reopen(), 0, Protection::ReadOnly, budget.clone()),
        Err(Error::InvalidSize)
    ));
    file.set_len(2 * PAGE).unwrap();
    assert!(matches!(
        Section::file(temp.reopen(), 0, Protection::ReadWrite, budget.clone()),
        Err(Error::AccessDenied)
    ));
    assert!(matches!(
        Section::file(
            temp.reopen(),
            3 * PAGE,
            Protection::ReadOnly,
            budget.clone()
        ),
        Err(Error::AccessDenied)
    ));
    let append = OpenOptions::new()
        .read(true)
        .append(true)
        .open(&temp.0)
        .unwrap();
    assert!(matches!(
        Section::file(append, 0, Protection::ReadWrite, budget.clone()),
        Err(Error::AccessDenied)
    ));
    let directory = File::open(std::env::temp_dir()).unwrap();
    assert!(matches!(
        Section::file(directory, 1, Protection::ReadOnly, budget.clone()),
        Err(Error::AccessDenied)
    ));
    let section = Section::file(temp.reopen(), 0, Protection::WriteCopy, budget.clone()).unwrap();
    assert_eq!(section.size(), 2 * PAGE);
    let mut copy = section.view(0, 2 * PAGE, Access::Copy).unwrap();
    file.set_len(PAGE).unwrap();
    let mut output = [0x55; 2];
    let read = section.view(0, 0, Access::Read).unwrap();
    assert!(
        matches!(read.read(PAGE - 1, &mut output), Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof)
    );
    // A host I/O error permits partial output; the caller must discard it.
    assert!(
        matches!(copy.write(PAGE - 1, &[1, 2]), Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof)
    );
    assert_eq!(copy.private_pages(), 0);
    file.set_len(2 * PAGE).unwrap();
    copy.write(PAGE - 1, &[1, 2]).unwrap();
    assert_eq!(bytes(&copy, PAGE - 1, 2), [1, 2]);
    assert_eq!(
        bytes(&section.view(0, 0, Access::Read).unwrap(), PAGE - 1, 2),
        [0, 0]
    );
}

#[test]
fn concurrent_views_share_one_storage_and_compete_for_commitment() {
    use std::sync::Barrier;
    let budget = CommitmentBudget::new(GRANULARITY + 4 * PAGE);
    let section = Section::anonymous(GRANULARITY, Protection::ReadWrite, budget.clone()).unwrap();
    let ready = Barrier::new(8);
    let hold = Barrier::new(8);
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|index| {
                let section = section.clone();
                let ready = &ready;
                let hold = &hold;
                scope.spawn(move || {
                    let shared = section
                        .view(0, 0, Access::SharedWrite)
                        .and_then(|mut view| {
                            view.write(index * PAGE, &[index as u8 + 1])?;
                            Ok(view)
                        });
                    // Reach both barriers before asserting any result, so a
                    // regression cannot strand the other workers at a barrier.
                    ready.wait();
                    let attempt = section.view(0, PAGE, Access::Copy);
                    hold.wait();
                    let shared = shared.unwrap();
                    assert_eq!(bytes(&shared, 7 * PAGE, 1), [8]);
                    match attempt {
                        Ok(mut copy) => {
                            copy.write(0, &[0xff]).unwrap();
                            assert_eq!(bytes(&shared, 0, 1), [1]);
                            true
                        }
                        Err(Error::CommitmentLimit) => false,
                        Err(error) => panic!("unexpected copy failure: {error:?}"),
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.into_iter().filter(|success| *success).count(), 4);
    let read = section.view(0, 0, Access::Read).unwrap();
    for index in 0..8 {
        assert_eq!(bytes(&read, index * PAGE, 1), [index as u8 + 1]);
    }
    assert_eq!(section.anonymous_pages(), 8);
    assert_eq!(budget.used(), GRANULARITY);
    drop((section, read));
    assert_eq!(budget.used(), 0);
}

#[cfg(target_os = "macos")]
mod support;

#[cfg(target_os = "macos")]
mod measurements {
    use super::*;
    use std::mem::MaybeUninit;

    const MIB: u64 = 1 << 20;
    const SIZE: u64 = 16 * MIB;

    fn footprint() -> u64 {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: libproc writes one RUSAGE_INFO_V4 into this buffer.
        let result = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V4,
                usage.as_mut_ptr().cast(),
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: libproc reported success for the requested structure.
        unsafe { usage.assume_init() }.ri_phys_footprint
    }

    #[test]
    #[ignore = "native footprint probe; run alone"]
    fn runtime_mapping_footprint() {
        use super::support::Guest;
        const IMPORTS: &[(&str, &str)] = &[
            ("kernel32.dll", "CreateFileMappingA"),
            ("kernel32.dll", "MapViewOfFile"),
            ("kernel32.dll", "FlushViewOfFile"),
            ("kernel32.dll", "UnmapViewOfFile"),
            ("kernel32.dll", "CloseHandle"),
        ];
        let mut guest = Guest::new(IMPORTS, &[]);
        let before = footprint();
        let mapping = guest.call("CreateFileMappingA", &[u64::MAX, 0, 4, 0, SIZE, 0]);
        assert_ne!(mapping, 0);
        let created = footprint();
        let view = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, 0]);
        assert_ne!(view, 0);
        let mapped = footprint();
        for index in 0..16 {
            assert_eq!(guest.memory.read_u8(view + index * MIB).unwrap(), 0);
            guest
                .memory
                .write_u8(view + index * MIB, index as u8 + 1)
                .unwrap();
        }
        for index in 0..16 {
            assert_eq!(
                guest.memory.read_u8(view + index * MIB).unwrap(),
                index as u8 + 1
            );
        }
        let touched = footprint();
        assert_eq!(guest.call("FlushViewOfFile", &[view, 0]), 1);
        let flushed = footprint();
        assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);
        assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
        let released = footprint();
        println!(
            "runtime mapping: physical footprint bytes before={before}, created={created}, mapped={mapped}, touched={touched}, flushed={flushed}, released={released}"
        );
    }

    #[test]
    #[ignore = "native footprint probe; run alone"]
    fn candidate_mapping_footprint() {
        let budget = CommitmentBudget::new(SIZE);
        let before = footprint();
        let section = Section::anonymous(SIZE, Protection::ReadWrite, budget.clone()).unwrap();
        let created = footprint();
        let mut view = section.view(0, 0, Access::SharedWrite).unwrap();
        let mapped = footprint();
        assert_eq!(section.anonymous_pages(), 0);
        for index in 0..16 {
            assert_eq!(bytes(&view, index * MIB, 1), [0]);
            view.write(index * MIB, &[index as u8 + 1]).unwrap();
        }
        for index in 0..16 {
            assert_eq!(bytes(&view, index * MIB, 1), [index as u8 + 1]);
        }
        let touched = footprint();
        assert_eq!(section.anonymous_pages(), 16);
        assert_eq!(budget.used(), SIZE);
        view.flush(0, 0).unwrap();
        let flushed = footprint();
        drop((view, section));
        assert_eq!(budget.used(), 0);
        let released = footprint();
        println!(
            "candidate mapping: physical footprint bytes before={before}, created={created}, mapped={mapped}, touched={touched}, flushed={flushed}, released={released}"
        );
    }
}
