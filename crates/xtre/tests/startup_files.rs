// SPDX-License-Identifier: GPL-3.0-or-later

//! Original guests transfer a journal through host-owned snapshots.

use xenora_loader::ExitReason;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, GraphicsBackend, PersistentInputs, PersistentSession,
    RuntimeSession, StartupReport,
};

const PRODUCER: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-files/xtre-startup-files-producer.exe");
const CONSUMER: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-files/xtre-startup-files-consumer.exe");
const PERSISTENT: &[u8] =
    include_bytes!("../../../fixtures/pe/xtre-startup-files/xtre-startup-files-persistent.exe");
const JOURNAL: &str = r"C:\journal.bin";
const ORIGINAL: &[u8] = &[0, 0x96, 0x0d, 0x0a, 0xff, 1, 0, 0x73];
const CHANGED: &[u8] = &[0xa5, 0x96, 0x0d, 0x0a, 0xff, 1, 0, 0x73];

fn consumer(exit_code: u32) -> RuntimeSession {
    RuntimeSession::new(ApplicationConfig::single(
        "consumer.exe",
        CONSUMER,
        exit_code,
    ))
    .expect("prepare the consumer")
}

fn assert_clean_exit(report: &StartupReport, exit_code: u32) {
    assert_eq!(report.exit_reason, ExitReason::ProcessExit(exit_code));
    assert_eq!(report.exit_status, Some(exit_code));
    assert_eq!(report.open_handles, 0);
}

#[test]
fn transfer_an_exact_journal_between_isolated_guests() {
    let producer = RuntimeSession::new(ApplicationConfig::single("producer.exe", PRODUCER, 0))
        .expect("prepare the producer");
    let producer_state = producer.state();
    assert_clean_exit(&producer.launch().expect("write the journal"), 0);
    let snapshot = producer_state
        .file_contents(JOURNAL)
        .expect("snapshot the producer journal");
    assert_eq!(snapshot, ORIGINAL);

    let fresh = consumer(2);
    let fresh_state = fresh.state();
    assert_eq!(fresh_state.file_contents(JOURNAL), None);
    assert_clean_exit(&fresh.launch().expect("guest observes file not found"), 2);

    let seeded = consumer(0)
        .with_startup_files(vec![(String::from("C:/./Journal.Bin"), snapshot.clone())])
        .expect("admit an independent copy");
    let seeded_state = seeded.state();
    assert_eq!(
        seeded_state.file_contents(JOURNAL).as_deref(),
        Some(ORIGINAL)
    );
    assert_clean_exit(&seeded.launch().expect("check and modify the copy"), 0);
    assert_eq!(
        seeded_state.file_contents(JOURNAL).as_deref(),
        Some(CHANGED)
    );
    assert_eq!(
        producer_state.file_contents(JOURNAL).as_deref(),
        Some(ORIGINAL)
    );
    assert_eq!(snapshot, ORIGINAL);
}

#[test]
fn persistent_replay_accepts_the_same_startup_files() {
    let config = ApplicationConfig::single("persistent.exe", PERSISTENT, 0)
        .with_graphics_backend(GraphicsBackend::Reference);
    let session = PersistentSession::new_with_replay_clock(config, PersistentInputs::new().stop())
        .expect("prepare persistent replay")
        .with_startup_files(vec![(JOURNAL.to_owned(), ORIGINAL.to_vec())])
        .expect("seed the replay drive");
    let state = session.state();
    let report = session.launch().expect("check and modify the replay copy");
    assert_clean_exit(&report.startup, 0);
    assert!(report.frames.is_empty());
    assert_eq!(state.file_contents(JOURNAL).as_deref(), Some(CHANGED));
}

#[test]
fn invalid_batches_leave_the_drive_unchanged() {
    let long_path = "𝄞".repeat(130);
    for invalid in [
        "",
        r"C:\",
        r"D:\Other.bin",
        r"\\server\share\file.bin",
        r"absent\file.bin",
        r"C:\NUL.bin",
        r"C:\consumer.exe",
        r"C:\.\early.bin",
        r"C:\path.bin\",
        "nul\0byte.bin",
        long_path.as_str(),
    ] {
        let session = consumer(0);
        let state = session.state();
        let failure = session
            .with_startup_files(vec![
                ("early.bin".to_owned(), vec![1]),
                (invalid.to_owned(), vec![2]),
            ])
            .err()
            .expect("reject the batch");
        assert_eq!(failure.phase, FailurePhase::Config, "{invalid:?}");
        assert_eq!(failure.code, "startup-files", "{invalid:?}");
        assert_eq!(state.file_contents("early.bin"), None, "{invalid:?}");
        assert_eq!(
            state.file_contents("consumer.exe").as_deref(),
            Some(CONSUMER)
        );
    }
}

#[test]
fn batch_limits_account_for_already_installed_files() {
    let session = consumer(0)
        .with_startup_files(vec![("empty.bin".to_owned(), vec![])])
        .expect("admit an empty file");
    let state = session.state();
    let limit = 16 * 1024 * 1024;
    let failure = session
        .with_startup_files(vec![
            ("early.bin".to_owned(), vec![1]),
            ("full.bin".to_owned(), vec![7; limit - 1]),
        ])
        .err()
        .expect("the existing executable leaves less than the submitted bytes");
    assert_eq!(failure.code, "startup-files");
    assert_eq!(state.file_contents("early.bin"), None);
    assert_eq!(state.file_contents("full.bin"), None);
    assert_eq!(
        state.file_contents("empty.bin").as_deref(),
        Some([].as_slice())
    );

    let files = (0..256)
        .map(|index| (format!("batch-{index}.bin"), Vec::new()))
        .collect();
    let session = consumer(0);
    let state = session.state();
    let failure = session
        .with_startup_files(files)
        .err()
        .expect("the existing executable occupies one entry");
    assert_eq!(failure.code, "startup-files");
    assert_eq!(state.file_contents("batch-0.bin"), None);
    assert_eq!(
        state.file_contents("consumer.exe").as_deref(),
        Some(CONSUMER)
    );
}
