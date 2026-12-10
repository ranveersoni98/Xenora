// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end cabinet.dll File Compression Interface (FCI) and File
//! Decompression Interface (FDI) coverage. A PE32+ guest builds a cabinet with
//! FCI, checks it with `FDIIsCabinet`, extracts it with `FDICopy` and compares
//! the bytes, all through callbacks it supplies over in-memory files. The
//! Compression API round trip runs as a regression in the same image.
//!
//! Evidence scope: the witness and the services share one reading of the
//! public `fci.h` and `fdi.h`, so agreement between them says nothing about
//! Windows or Xbox behavior. The guest also saves the cabinets it built to the
//! synthetic drive. This harness regenerates the file contents on its own and
//! parses those cabinets with `xenora-compress`; an ignored test has libarchive
//! (`bsdtar`) extract them as well.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use xenora_compress::cab;
use xenora_loader::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, run_synthetic_startup_interpreted_scheduled, run_synthetic_startup_scheduled,
};

const BUDGET: usize = 80_000_000;

const SMALL_SIZE: usize = 200;
const BIG_SIZE: usize = 48_000;
const BIN_SIZE: usize = 6_000;
const VFS_SIZE: usize = 1_000;

fn build_image() -> Vec<u8> {
    let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cabinet-fci-fdi-{}", std::process::id()));
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pe/cabinet-fci-fdi/build.sh");
    let build = Command::new("sh")
        .arg(script)
        .arg(&output)
        .output()
        .expect("build cabinet FCI/FDI witness");
    assert!(
        build.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    std::fs::read(&output).expect("read compiled cabinet FCI/FDI witness")
}

/// The file the second scenario passes to `FCIAddFile` without a
/// `pfnfcigoi`; the guest reads it from the synthetic drive.
fn drive_source() -> Vec<u8> {
    (0..VFS_SIZE as u32).map(|i| (i * 7 + 3) as u8).collect()
}

/// The guest's linear congruential generator, written again here so the
/// expected file contents do not come from the code under test.
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0 >> 8
    }
}

fn text(size: usize, seed: u32) -> Vec<u8> {
    const WORDS: [&str; 8] = [
        "cabinet ", "folder ", "block ", "mszip ", "window ", "offset ", "match\n", "data ",
    ];
    let mut rng = Lcg(seed);
    let mut out = Vec::with_capacity(size);
    while out.len() < size {
        let word = WORDS[(rng.next() % 8) as usize].as_bytes();
        let room = size - out.len();
        out.extend_from_slice(&word[..word.len().min(room)]);
    }
    out
}

fn binary(size: usize, seed: u32) -> Vec<u8> {
    let mut rng = Lcg(seed);
    (0..size).map(|_| rng.next() as u8).collect()
}

fn state_and_registry() -> (Arc<ServicesState>, ImportRegistry) {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    state.install_drive_file("src\\vfs.txt", &drive_source());
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    (state, registry)
}

fn layout() -> StartupLayout {
    StartupLayout {
        image_base: 0x2_6300_0000,
        stack_top: 0x2_1301_0000,
        tls_base: 0x3_1300_0000,
    }
}

fn run_dbt(quantum: usize) -> Arc<ServicesState> {
    let image = build_image();
    let (state, registry) = state_and_registry();
    let result = run_synthetic_startup_scheduled(
        &image,
        layout(),
        registry,
        Arc::clone(&state),
        BUDGET,
        quantum,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("cabinet FCI/FDI witness: {error}"));
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    state
}

fn run_interpreted() -> Arc<ServicesState> {
    let image = build_image();
    let (state, registry) = state_and_registry();
    let result = run_synthetic_startup_interpreted_scheduled(
        &image,
        layout(),
        registry,
        Arc::clone(&state),
        BUDGET,
        64,
        |_| {},
    )
    .unwrap_or_else(|error| panic!("cabinet FCI/FDI witness: {error}"));
    assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    state
}

/// The three files of the first cabinet, in the order the guest added them:
/// name in the cabinet, bytes, folder index and attributes.
fn expected_files() -> Vec<(&'static str, Vec<u8>, u16, u16)> {
    vec![
        ("small.txt", text(SMALL_SIZE, 11), 0, 0x20),
        ("docs\\big.txt", text(BIG_SIZE, 22), 0, 0x20),
        // Added with fExecute set: the executable attribute joins archive.
        ("data.bin", binary(BIN_SIZE, 33), 1, 0x60),
    ]
}

/// Parse the cabinets the guest saved and compare them with contents this
/// harness generated itself.
fn check_exported_cabinets(state: &ServicesState) {
    let bytes = state
        .read_drive_file("C:\\export\\test.cab")
        .expect("the guest saved test.cab");
    let cabinet = cab::parse(&bytes).expect("the FCI cabinet parses");
    assert_eq!(cabinet.cabinet_size as usize, bytes.len());
    assert_eq!(cabinet.folder_count, 2, "FlushFolder makes a second folder");
    assert_eq!(cabinet.file_count, 3);
    assert_eq!(cabinet.set_id, 0x1234);
    assert_eq!(cabinet.cabinet_index, 0, "a set of one is cabinet 0");
    assert!(!cabinet.has_reserved);
    let expected = expected_files();
    assert_eq!(cabinet.files.len(), expected.len());
    for (file, (name, data, folder, attributes)) in cabinet.files.iter().zip(&expected) {
        assert_eq!(file.name, *name);
        assert_eq!(file.size as usize, data.len(), "{name}");
        assert_eq!(file.folder_index, *folder, "{name}");
        assert_eq!(file.attributes, *attributes, "{name}");
        assert_eq!((file.date, file.time), (0x5d89, 0x6bca), "{name}");
        assert!(
            cabinet.extract(name).expect("extract") == *data,
            "{name}: the cabinet holds different bytes than the guest was given"
        );
    }
    // MSZIP actually compressed the repetitive text.
    assert!(bytes.len() < BIG_SIZE / 2 + BIN_SIZE + 2000);

    let bytes = state
        .read_drive_file("C:\\export\\vfs.cab")
        .expect("the guest saved vfs.cab");
    let cabinet = cab::parse(&bytes).expect("the default-source cabinet parses");
    assert_eq!(cabinet.files.len(), 1);
    assert_eq!(cabinet.files[0].name, "vfs.txt");
    assert_eq!(cabinet.set_id, 7);
    assert_eq!(
        cabinet.extract("vfs.txt").expect("extract"),
        drive_source(),
        "a source read from the synthetic drive is stored unchanged"
    );
}

#[test]
fn dbt_fci_fdi_round_trip() {
    check_exported_cabinets(&run_dbt(64));
}

#[test]
fn dbt_fci_fdi_round_trip_quantum_1() {
    check_exported_cabinets(&run_dbt(1));
}

#[test]
fn interpreter_fci_fdi_round_trip() {
    check_exported_cabinets(&run_interpreted());
}

fn collect_files(dir: &Path, found: &mut Vec<Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, found);
        } else if path.extension().is_none_or(|ext| ext != "cab") {
            found.push(std::fs::read(&path).unwrap());
        }
    }
}

/// libarchive reads the cabinets built through FCI. The whole archive is
/// extracted: asking for one name makes libarchive report a checksum error
/// for a block it read only partly (see `xenora-compress` tests).
#[test]
#[ignore = "needs bsdtar (libarchive); run with --ignored"]
fn live_libarchive_reads_the_guest_built_cabinets() {
    let state = run_interpreted();
    let expected_first: Vec<Vec<u8>> = expected_files().into_iter().map(|f| f.1).collect();
    for (path, mut expected) in [
        ("C:\\export\\test.cab", expected_first),
        ("C:\\export\\vfs.cab", vec![drive_source()]),
    ] {
        let bytes = state.read_drive_file(path).expect("the guest saved it");
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "cabinet-fci-libarchive-{}-{}",
            std::process::id(),
            expected.len()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("guest.cab"), &bytes).unwrap();
        let output = Command::new("bsdtar")
            .arg("-xf")
            .arg(dir.join("guest.cab"))
            .arg("-C")
            .arg(&dir)
            .output()
            .expect("bsdtar must be installed to run the live oracle");
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{path}: bsdtar failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut found = Vec::new();
        collect_files(&dir, &mut found);
        found.sort();
        expected.sort();
        assert!(
            found == expected,
            "{path}: libarchive extracted different bytes"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
