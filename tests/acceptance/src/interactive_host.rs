// SPDX-License-Identifier: GPL-3.0-or-later

//! The V6 cross-host check: the same inputs through `xenora-pe-session`.

use std::path::Path;
use std::process::{Command, Stdio};

use xenora_xtre::GraphicsBackend;

use crate::interactive::{FRAMES, GUEST, frames, gpu, inputs, plan, record, session};
use crate::record::{Failure, FailureClass, Record};

/// Run the same inputs through the `xenora-pe-session` supervisor and worker,
/// the second host of the shared protocol, and compare every frame digest.
pub fn check_pe_session(binary: &Path, backend: GraphicsBackend) -> Record {
    let values = inputs(0x5631_0001, FRAMES);
    let mut record = record(
        backend,
        "pe-session-agrees",
        "xenora-pe-session presents the same frames as XTRE".into(),
    );
    record.runtime = format!("xenora-pe-session, {} backend", gpu(backend).0);
    record.cleanup = "worker process exits".into();
    let compare = || -> Result<(usize, usize), String> {
        let guest = std::env::temp_dir().join(format!(
            "xenora-v6-{}-{}.exe",
            std::process::id(),
            gpu(backend).0
        ));
        std::fs::write(&guest, GUEST).map_err(|error| error.to_string())?;
        let script: String = values.iter().map(|value| format!("{value}\n")).collect();
        let input = guest.with_extension("txt");
        std::fs::write(&input, script).map_err(|error| error.to_string())?;
        // The child gets only the Metal validation settings. The supervisor's
        // own phase deadlines bound how long it can run.
        let output = Command::new(binary)
            .env_clear()
            .envs(
                std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("MTL_")),
            )
            .args(["--experimental", "--deterministic-clock", "--pe"])
            .arg(&guest)
            .args(["--graphics-backend", gpu(backend).0])
            .args(["--max-steps", "10000000"])
            .stdin(Stdio::from(
                std::fs::File::open(&input).map_err(|error| error.to_string())?,
            ))
            .output();
        let _ = std::fs::remove_file(&guest);
        let _ = std::fs::remove_file(&input);
        let output = output.map_err(|error| format!("start {}: {error}", binary.display()))?;
        let text = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !text.lines().any(|line| line == "done frames=64") {
            return Err(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let reported: Vec<&str> = text
            .lines()
            .filter_map(|line| line.split_once(" sha256=").map(|(_, hash)| hash))
            .collect();
        let hosted = session(backend, plan(&values));
        let expected: Vec<String> = frames(&hosted)
            .iter()
            .map(|frame| {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(&frame.rgba))
            })
            .collect();
        let matching = reported
            .iter()
            .zip(&expected)
            .filter(|(a, b)| **a == b.as_str())
            .count();
        Ok((matching, reported.len()))
    };
    match compare() {
        Ok((matching, total)) => {
            record.actual = format!("{matching} of {total} frame digests match");
            record.failure = (matching != FRAMES || total != FRAMES)
                .then(|| Failure::new(FailureClass::Divergence, record.actual.clone()));
        }
        Err(error) => record.failure = Some(Failure::new(FailureClass::Setup, error)),
    }
    record
}
