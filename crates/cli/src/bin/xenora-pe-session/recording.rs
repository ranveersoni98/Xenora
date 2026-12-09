// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use xenora::guest_file_export::SupervisorExport;

use super::wire::MAX_FRAMES;

/// The supervisor collects only inputs whose frame has been acknowledged and sent.
pub(super) struct ReplayRecording {
    stage: SupervisorExport,
    file: File,
    inputs: Vec<u32>,
}

impl ReplayRecording {
    pub(super) fn stage(destination: &Path) -> io::Result<Self> {
        let (stage, file) = SupervisorExport::stage(destination)?;
        Ok(Self {
            stage,
            file,
            inputs: Vec::new(),
        })
    }

    pub(super) fn accept(&mut self, input: u32) {
        // The supervisor rejects another input at the same cap before sending it.
        debug_assert!(self.inputs.len() < MAX_FRAMES);
        self.inputs.push(input);
    }

    pub(super) fn publish(self) -> io::Result<()> {
        let Self {
            stage,
            mut file,
            inputs,
        } = self;
        for input in inputs {
            writeln!(file, "{input}")?;
        }
        file.flush()?;
        drop(file);
        stage.publish_as("replay recording")
    }
}
