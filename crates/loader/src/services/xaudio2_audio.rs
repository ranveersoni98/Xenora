// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared guest audio output between XAudio2 and WASAPI.

use std::collections::VecDeque;

use xenora_audio::{AudioDiagnostics, RealtimeAudio};
use xenora_xaudio2::{EngineId, Error, VoiceId, clock::ProcessingEvent};

use crate::{memory::GuestMemory, services::ServicesState};

use super::XAudio2;

const FRAMES_PER_QUANTUM: usize = 480;
const CAPTURE_SAMPLES: usize = 48_000 * 2 * 2;

/// Statistics of guest audio rendering and delivery to the optional device.
#[derive(Debug, Clone, Copy, Default)]
pub struct GuestAudioDiagnostics {
    /// Number of frames produced by the guest runtime.
    pub mixed_frames: u64,
    /// Audio scheduling periods missed when the host was unable to run in time.
    pub missed_quanta: u64,
    /// Frames overwritten in the bounded offline capture.
    pub capture_dropped_frames: u64,
    /// Number of render or host-device failures.
    pub failures: u64,
    /// The native ring's real delivery/drop statistics, when open.
    pub native: Option<AudioDiagnostics>,
}

#[derive(Default)]
pub(crate) struct GuestAudioOutput {
    capture: VecDeque<f32>,
    native: Option<RealtimeAudio>,
    native_started: bool,
    device_state: Option<bool>,
    diagnostics: GuestAudioDiagnostics,
}

impl GuestAudioOutput {
    fn ensure_ready(&mut self) -> Result<(), Error> {
        let requested = match self.device_state {
            Some(requested) => requested,
            None => {
                let requested = match std::env::var("XENORA_AUDIO_OUTPUT").as_deref() {
                    Ok("coreaudio") => true,
                    Ok("offline") | Err(std::env::VarError::NotPresent) => false,
                    _ => {
                        return Err(Error::InvalidArg(
                            "XENORA_AUDIO_OUTPUT must be offline or coreaudio",
                        ));
                    }
                };
                self.device_state = Some(requested);
                requested
            }
        };
        if requested && self.native.is_none() {
            self.native =
                Some(RealtimeAudio::try_open_paused().map_err(|_| {
                    Error::DeviceInvalidated("CoreAudio output could not be opened")
                })?);
        }
        Ok(())
    }

    fn submit(&mut self, pcm: &[f32]) -> Result<(), Error> {
        if let Some(native) = self.native.as_mut() {
            native
                .push_interleaved(pcm)
                .map_err(|_| Error::DeviceInvalidated("CoreAudio ring rejected audio"))?;
            if !self.native_started && native.queued_frames() >= FRAMES_PER_QUANTUM * 2 {
                native
                    .start()
                    .map_err(|_| Error::DeviceInvalidated("CoreAudio output could not start"))?;
                self.native_started = true;
            }
            self.diagnostics.native = Some(native.diagnostics());
        }
        self.diagnostics.mixed_frames = self
            .diagnostics
            .mixed_frames
            .saturating_add((pcm.len() / 2) as u64);
        let drop = (self.capture.len() + pcm.len()).saturating_sub(CAPTURE_SAMPLES);
        self.capture.drain(..drop);
        self.diagnostics.capture_dropped_frames = self
            .diagnostics
            .capture_dropped_frames
            .saturating_add((drop / 2) as u64);
        self.capture.extend(pcm.iter().copied());
        Ok(())
    }

    fn diagnostics(&self) -> GuestAudioDiagnostics {
        let mut diagnostics = self.diagnostics;
        if let Some(native) = &self.native {
            diagnostics.native = Some(native.diagnostics());
        }
        diagnostics
    }
}

impl XAudio2 {
    pub(crate) fn record_missed_quanta(&mut self, missed: u64) {
        self.output.diagnostics.missed_quanta =
            self.output.diagnostics.missed_quanta.saturating_add(missed);
    }

    /// Snapshot the live engines participating in this device quantum. Pending
    /// operations are applied before any pass-start callback is visible.
    pub(crate) fn begin_processing_passes(&mut self) -> Result<Vec<EngineId>, Error> {
        let mut opened = Vec::new();
        for engine in self.runtime.engine_ids() {
            match self.runtime.begin_processing_pass(engine) {
                Ok(true) => opened.push(engine),
                Ok(false) => {}
                Err(error) => {
                    self.end_processing_passes(opened);
                    return Err(error);
                }
            }
        }
        Ok(opened)
    }

    pub(crate) fn end_processing_passes(&mut self, engines: Vec<EngineId>) {
        for engine in engines {
            // A guest may release an engine before the pass reaches its next
            // segment. Its retired generation has no pass state left to end.
            if self.runtime.engine_clock_running(engine).is_ok()
                && self.runtime.end_processing_pass(engine).is_err()
            {
                self.diagnostics.invalid_call += 1;
            }
        }
    }

    pub(crate) fn processing_pass_starts_for(
        &self,
        engines: &[EngineId],
        frames: usize,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        let mut events = Vec::new();
        for &engine in engines {
            if self.runtime.processing_pass_active(engine) {
                events.extend(self.runtime.engine_pass_starts_for_frames(engine, frames)?);
            }
        }
        Ok(events)
    }

    pub(crate) fn prepare_output(&mut self) -> Result<(), Error> {
        if self.output.device_state.is_none() {
            let interpolation = match std::env::var("XENORA_AUDIO_INTERPOLATION").as_deref() {
                Ok("linear") | Err(std::env::VarError::NotPresent) => {
                    xenora_xaudio2::mixer::Interpolation::Linear
                }
                Ok("cubic") => xenora_xaudio2::mixer::Interpolation::Cubic,
                _ => {
                    return Err(Error::InvalidArg(
                        "XENORA_AUDIO_INTERPOLATION must be linear or cubic",
                    ));
                }
            };
            self.runtime.set_interpolation(interpolation);
        }
        self.output.ensure_ready().inspect_err(|_| {
            self.output.diagnostics.failures = self.output.diagnostics.failures.saturating_add(1);
        })
    }

    pub(crate) fn prepare_render_events(
        &mut self,
        engines: &[EngineId],
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        let mut events = Vec::new();
        for &engine in engines {
            if self.runtime.processing_pass_active(engine) {
                events.extend(self.runtime.prepare_render_events(engine)?);
            }
        }
        Ok(events)
    }

    pub(crate) fn finish_render_events(
        &mut self,
        engines: &[EngineId],
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        let mut events = Vec::new();
        for &engine in engines {
            if self.runtime.processing_pass_active(engine) {
                events.extend(self.runtime.finish_render_events(engine)?);
            }
        }
        Ok(events)
    }

    pub(crate) fn render_segment_limit(
        &self,
        engines: &[EngineId],
        maximum: usize,
    ) -> Result<usize, Error> {
        let mut limit = maximum;
        for &engine in engines {
            if self.runtime.processing_pass_active(engine) {
                limit = self.runtime.render_segment_limit(engine, limit)?;
            }
        }
        Ok(limit)
    }

    pub(crate) fn render_segment(
        &mut self,
        engines: &[EngineId],
        memory: &GuestMemory,
        wasapi_pcm: &[f32],
        frames: usize,
    ) -> Result<xenora_xaudio2::mixer::RenderedAudio<f32>, Error> {
        if frames == 0 || frames > FRAMES_PER_QUANTUM || wasapi_pcm.len() != frames * 2 {
            return Err(Error::InvalidArg("invalid audio render segment"));
        }
        let mut pcm: Vec<f64> = wasapi_pcm.iter().copied().map(f64::from).collect();
        let mut events = Vec::new();
        for &engine in engines {
            if !self.runtime.processing_pass_active(engine)
                || self.runtime.mastering_voice(engine).is_err()
            {
                continue;
            }
            // A failing source's cursor was left uncommitted. Stop it and
            // notify its guest before retrying the unaffected voices. A bus
            // failure stops only that engine; other engines keep their PCM.
            loop {
                let result = self.runtime.render_engine_segment_unclipped(
                    engine,
                    frames,
                    |address, output| {
                        memory.read_bytes(address, output).map_err(|_| {
                            Error::Pointer("queued audio memory is no longer readable")
                        })
                    },
                );
                match result {
                    Ok((mixed, voice_events)) => {
                        for (dst, src) in pcm.iter_mut().zip(mixed) {
                            *dst += src;
                        }
                        events.extend(voice_events);
                        break;
                    }
                    Err(failure) => {
                        self.output.diagnostics.failures =
                            self.output.diagnostics.failures.saturating_add(1);
                        if let Some(voice) = failure.voice {
                            self.runtime.stop_failed_source(voice)?;
                            events.push((
                                voice,
                                ProcessingEvent::VoiceError {
                                    context: failure.context,
                                    error: failure.error.hresult(),
                                },
                            ));
                        } else {
                            self.runtime.stop_engine(engine)?;
                            break;
                        }
                    }
                }
            }
        }
        if pcm.iter().any(|sample| !sample.is_finite()) {
            self.output.diagnostics.failures = self.output.diagnostics.failures.saturating_add(1);
            return Err(Error::InvalidArg("shared audio mix is nonfinite"));
        }
        let pcm = pcm
            .into_iter()
            .map(|sample| sample.clamp(-1.0, 1.0) as f32)
            .collect();
        Ok((pcm, events))
    }

    pub(crate) fn submit_render_quantum(&mut self, pcm: &[f32]) -> Result<(), Error> {
        if pcm.len() != FRAMES_PER_QUANTUM * 2 {
            return Err(Error::InvalidArg("incomplete audio processing pass"));
        }
        self.output.submit(pcm).inspect_err(|_| {
            self.output.diagnostics.failures = self.output.diagnostics.failures.saturating_add(1);
        })
    }

    pub(crate) fn quiesce_output(&mut self) -> bool {
        if let Some(native) = self.output.native.as_mut()
            && native.queued_frames() > 0
        {
            if !self.output.native_started {
                if native.start().is_err() {
                    self.output.diagnostics.failures =
                        self.output.diagnostics.failures.saturating_add(1);
                    self.output.native.take();
                    return false;
                }
                self.output.native_started = true;
            }
            return true;
        }
        if self.output.native.is_some() {
            let native = self.output.native.take().expect("open native output");
            self.output.native_started = false;
            self.output.diagnostics.native = Some(native.diagnostics());
            if native.close().is_err() {
                self.output.diagnostics.failures =
                    self.output.diagnostics.failures.saturating_add(1);
            }
        }
        false
    }
}

impl ServicesState {
    /// Current guest render statistics and optional native ring diagnostics.
    pub fn guest_audio_diagnostics(&self) -> GuestAudioDiagnostics {
        self.xaudio2().output.diagnostics()
    }

    /// Returns and clears the bounded headless capture, in interleaved stereo
    /// at 48 kHz. The same samples are submitted to the opt-in device.
    pub fn take_guest_audio_samples(&self) -> Vec<f32> {
        self.xaudio2().output.capture.drain(..).collect()
    }
}
