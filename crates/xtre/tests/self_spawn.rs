// SPDX-License-Identifier: GPL-3.0-or-later

//! The original CreateProcess guest exercises XTRE's single-image startup,
//! deferred child execution, pipe redirection, and process exit.

use std::path::Path;
use std::process::Command;

use xenora_loader::ExitReason;
use xenora_xtre::{ApplicationConfig, RuntimeSession};

const GUEST: &str = "guest-createprocess.exe";

#[test]
fn single_image_session_starts_its_own_guest_child() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("xtre-self-spawn-{}", std::process::id()));
    let build = Command::new("sh")
        .arg(repository.join("tests/compat_fixtures/build-guest-createprocess.sh"))
        .arg(&directory)
        .output()
        .expect("run the original CreateProcess fixture builder");
    assert!(
        build.status.success(),
        "CreateProcess fixture build failed:\n{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let bytes = std::fs::read(directory.join(GUEST)).expect("read the original CreateProcess PE");
    let session = RuntimeSession::new(ApplicationConfig::single(GUEST, bytes.clone(), 0))
        .expect("prepare the XTRE session");
    let state = session.state();
    let report = session
        .launch()
        .unwrap_or_else(|failure| panic!("{failure}\nstdout: {:?}", state.standard_output()));

    assert_eq!(report.exit_reason, ExitReason::ProcessExit(0));
    assert_eq!(report.exit_status, Some(0));
    assert_eq!(report.open_handles, 0);
    assert_eq!(
        report.standard_output,
        b"guest cp: payload intact, status 42\r\n"
    );
    assert_eq!(
        state
            .file_contents(r"C:\guest-createprocess.exe")
            .as_deref(),
        Some(bytes.as_slice())
    );
}
