// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared guest audio output between XAudio2 and WASAPI.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use xenora_audio::{AudioDiagnostics, RealtimeAudio};
use xenora_xaudio2::{EngineId, Error, VoiceId, clock::ProcessingEvent};

use crate::{memory::GuestMemory, services::ServicesState};

use super::{XAudio2, xaudio2_log_enabled};

const FRAMES_PER_QUANTUM: usize = 480;
const CAPTURE_SAMPLES: usize = 48_000 * 2 * 2;
// The default native ring holds about 171ms of PCM. Allow a full second
// for device scheduling delays before treating a stalled drain as failed.
const NATIVE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const NATIVE_STALL_TIMEOUT: Duration = Duration::from_secs(1);

/// Statistics of guest audio rendering and delivery to the optional device.
#[derive(Debug, Clone, Copy, Default)]
pub struct GuestAudioDiagnostics {
    /// Number of frames produced by the guest runtime.
    pub mixed_frames: u64,
    /// Mixer quanta submitted to the output (`FRAMES_PER_QUANTUM` frames
    /// each, one per scheduler audio-pump turn that renders). With
    /// `XENORA_XAUDIO2_LOG=1` the periodic `[xaudio2] mixer` line derives
    /// blocks/sec from this counter: about 100/s at realtime pacing
    /// (480 frames per 10 ms), lower when scheduler turns lag wall time.
    pub mixer_blocks: u64,
    /// Audio scheduling periods missed when the host was unable to run in time.
    pub missed_quanta: u64,
    /// Frames overwritten in the bounded offline capture.
    pub capture_dropped_frames: u64,
    /// Number of render or host-device failures.
    pub failures: u64,
    /// The native ring's real delivery/drop statistics, when open.
    pub native: Option<AudioDiagnostics>,
    /// Why CoreAudio fell back to offline capture, when it did. Both
    /// automatic and explicit `coreaudio` open failures degrade to
    /// offline silent pacing; the reason is recorded here (and the
    /// failure counted) instead of failing the guest.
    pub coreaudio_fallback: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct GuestAudioOutput {
    capture: VecDeque<f32>,
    native: Option<RealtimeAudio>,
    native_started: bool,
    native_progress: Option<(u64, Instant)>,
    drain_deadline: Option<Instant>,
    native_failure: Option<&'static str>,
    native_finishing: bool,
    native_automatic: bool,
    native_fallback: Option<&'static str>,
    device_state: Option<bool>,
    diagnostics: GuestAudioDiagnostics,
    /// Wall-clock anchor and block count of the last sampled mixer log
    /// line, for the blocks/sec derivation in `submit`.
    mixer_trace_anchor: Option<(Instant, u64)>,
}

impl GuestAudioOutput {
    fn ensure_ready(&mut self) -> Result<(), Error> {
        let requested = match self.device_state {
            Some(requested) => requested,
            None => {
                let (requested, automatic) = match std::env::var("XENORA_AUDIO_OUTPUT") {
                    Ok(value) => resolve_backend(Some(&value))?,
                    Err(std::env::VarError::NotPresent) => resolve_backend(None)?,
                    Err(_) => {
                        return Err(Error::InvalidArg(
                            "XENORA_AUDIO_OUTPUT must be offline or coreaudio",
                        ));
                    }
                };
                self.native_automatic = automatic;
                self.device_state = Some(requested);
                requested
            }
        };
        if requested {
            self.reap_finished();
            self.check_native_failure()?;
            if self.native_finishing {
                return Err(Error::DeviceInvalidated(
                    "CoreAudio output is still closing",
                ));
            }
            if self.native.is_none() {
                let result = RealtimeAudio::try_open_paused();
                self.accept_open_result(result)?;
            }
        }
        Ok(())
    }

    /// Degrade to offline silent pacing: stop requesting the native
    /// device for this session, record why, and count the failure.
    /// Rendering continues into the capture ring (which discards past
    /// its bound), so started voices keep advancing SamplesPlayed and
    /// BufferEnd callbacks fire on the normal pump schedule.
    fn degrade_to_offline(&mut self, reason: &'static str) {
        self.device_state = Some(false);
        self.native_fallback = Some(reason);
        self.diagnostics.failures = self.diagnostics.failures.saturating_add(1);
    }

    /// Apply a native-open outcome. Any open failure — automatic or an
    /// explicit `XENORA_AUDIO_OUTPUT=coreaudio` request — degrades to
    /// offline silent pacing instead of an error.
    ///
    /// Rationale (deliberate change from the earlier explicit-request
    /// error): host-device absence is a host condition, not a
    /// guest-visible device invalidation. Latching `DeviceInvalidated`
    /// here destroys the mastering voice / refuses voice starts, which
    /// freezes SamplesPlayed and stalls guests that pace video by
    /// audio callbacks (the Bink sync-by-audio shape). Offline capture
    /// keeps the pump rendering quanta and advancing buffers, with the
    /// failure recorded loudly in diagnostics. `DeviceInvalidated`
    /// remains reserved for loss of a device that opened and started
    /// successfully (mid-stream), handled by `latch_native_failure`.
    fn accept_open_result(
        &mut self,
        result: Result<RealtimeAudio, xenora_audio::AudioError>,
    ) -> Result<(), Error> {
        match result {
            Ok(native) => {
                self.native = Some(native);
                Ok(())
            }
            Err(_) => {
                let reason = if self.native_automatic {
                    "CoreAudio output unavailable; using offline capture"
                } else {
                    "CoreAudio output unavailable (explicit coreaudio request); using offline silent pacing"
                };
                self.degrade_to_offline(reason);
                Ok(())
            }
        }
    }

    fn submit(&mut self, pcm: &[f32]) -> Result<(), Error> {
        self.drain_deadline = None;
        self.reap_finished();
        self.check_native_failure()?;
        if self.device_state == Some(true) && (self.native_finishing || self.native.is_none()) {
            return Err(Error::DeviceInvalidated("CoreAudio output is unavailable"));
        }
        // A failure before the device ever started successfully degrades
        // to offline silent pacing like an open failure (the quantum
        // still lands in the capture ring below); only a failure after
        // a successful start is a mid-stream loss and latches.
        let mut degrade_reason: Option<&'static str> = None;
        if let Some(native) = self.native.as_mut() {
            let queue_was_empty = native.queued_frames() == 0;
            if native.push_interleaved(pcm).is_err() {
                if self.native_started {
                    return Err(self.latch_native_failure("CoreAudio ring rejected audio"));
                }
                degrade_reason = Some(
                    "CoreAudio output unavailable before starting; using offline silent pacing",
                );
            } else {
                if !self.native_started && native.queued_frames() >= FRAMES_PER_QUANTUM * 2 {
                    match native.start() {
                        Ok(_) => self.native_started = true,
                        Err(_) => {
                            degrade_reason = Some(
                                "CoreAudio output could not start; using offline silent pacing",
                            );
                        }
                    }
                }
                if degrade_reason.is_none() {
                    let diagnostics = native.diagnostics();
                    self.diagnostics.native = Some(diagnostics);
                    if self.native_started
                        && self
                            .observe_native_progress(
                                diagnostics.rendered_frames,
                                Instant::now(),
                                queue_was_empty,
                            )
                            .is_err()
                    {
                        return Err(
                            self.latch_native_failure("CoreAudio output stopped consuming audio")
                        );
                    }
                }
            }
        }
        if let Some(reason) = degrade_reason {
            if let Some(native) = self.native.as_mut() {
                self.diagnostics.native = Some(native.diagnostics());
            }
            // Dropping the handle shuts the driver thread down (bounded
            // by the audio crate's control timeout).
            drop(self.native.take());
            self.degrade_to_offline(reason);
        }
        self.diagnostics.mixed_frames = self
            .diagnostics
            .mixed_frames
            .saturating_add((pcm.len() / 2) as u64);
        self.diagnostics.mixer_blocks = self.diagnostics.mixer_blocks.saturating_add(1);
        if xaudio2_log_enabled() {
            let blocks = self.diagnostics.mixer_blocks;
            if blocks <= 16 || blocks % 512 == 0 {
                let now = Instant::now();
                let blocks_per_sec = match self.mixer_trace_anchor {
                    Some((anchor, anchor_blocks)) => {
                        let elapsed_ms = now.duration_since(anchor).as_millis() as u64;
                        if elapsed_ms > 0 {
                            (blocks - anchor_blocks) * 1000 / elapsed_ms
                        } else {
                            0
                        }
                    }
                    None => 0,
                };
                self.mixer_trace_anchor = Some((now, blocks));
                let snapshot = self.diagnostics();
                let (submitted, rendered, underrun, underrun_events, rejected, buckets) =
                    match snapshot.native {
                        Some(native) => (
                            native.submitted_frames,
                            native.rendered_frames,
                            native.underrun_frames,
                            native.underrun_events,
                            native.rejected_frames,
                            native.callback_duration_buckets,
                        ),
                        None => (0, 0, 0, 0, 0, [0; xenora_audio::CALLBACK_DURATION_BUCKETS]),
                    };
                eprintln!(
                    "[xaudio2] mixer blocks={blocks} blocks_per_sec={blocks_per_sec} \
                     mixed_frames={} missed_quanta={} failures={} output_sample_rate={} \
                     native_submitted_frames={submitted} native_rendered_frames={rendered} \
                     native_underrun_frames={underrun} native_underrun_events={underrun_events} \
                     native_rejected_frames={rejected} callback_duration_buckets={buckets:?} \
                     coreaudio_fallback={:?}",
                    snapshot.mixed_frames,
                    snapshot.missed_quanta,
                    snapshot.failures,
                    xenora_audio::SAMPLE_RATE,
                    snapshot.coreaudio_fallback,
                );
            }
        }
        let drop = (self.capture.len() + pcm.len()).saturating_sub(CAPTURE_SAMPLES);
        self.capture.drain(..drop);
        self.diagnostics.capture_dropped_frames = self
            .diagnostics
            .capture_dropped_frames
            .saturating_add((drop / 2) as u64);
        self.capture.extend(pcm.iter().copied());
        Ok(())
    }

    fn check_native_failure(&self) -> Result<(), Error> {
        match self.native_failure {
            Some(reason) => Err(Error::DeviceInvalidated(reason)),
            None => Ok(()),
        }
    }

    fn latch_native_failure(&mut self, reason: &'static str) -> Error {
        let reason = *self.native_failure.get_or_insert(reason);
        self.finish_output();
        Error::DeviceInvalidated(reason)
    }

    fn finish_output(&mut self) {
        self.native_progress = None;
        self.drain_deadline = None;
        if self.native_finishing {
            return;
        }
        if let Some(native) = self.native.as_mut() {
            self.native_finishing = true;
            if native.finish().is_err() {
                self.native_failure
                    .get_or_insert("CoreAudio output could not finish");
                self.diagnostics.failures = self.diagnostics.failures.saturating_add(1);
            }
        }
    }

    fn reap_finished(&mut self) {
        if self.native.as_ref().is_some_and(RealtimeAudio::is_finished) {
            let native = self.native.take().expect("finished native driver");
            self.diagnostics.native = Some(native.diagnostics());
            let was_started = self.native_started;
            let finishing = self.native_finishing;
            let close_failed = native.close().is_err();
            self.native_finishing = false;
            self.native_started = false;
            self.native_progress = None;
            self.drain_deadline = None;
            if close_failed || !finishing {
                if was_started {
                    self.native_failure.get_or_insert(
                        "CoreAudio output owner exited unexpectedly or failed to close",
                    );
                    self.diagnostics.failures = self.diagnostics.failures.saturating_add(1);
                } else {
                    // The owner exited before the device ever started
                    // successfully: degrade like an open failure instead
                    // of latching DeviceInvalidated (see
                    // `accept_open_result`).
                    self.degrade_to_offline(
                        "CoreAudio output exited before starting; using offline silent pacing",
                    );
                }
            }
        }
    }

    fn observe_native_progress(
        &mut self,
        rendered: u64,
        now: Instant,
        queue_was_empty: bool,
    ) -> Result<(), Error> {
        // A device cannot consume frames while the producer is idle. Time
        // without queued frames is not evidence that playback has stalled.
        if queue_was_empty {
            self.native_progress = None;
        }
        if let Some((previous_frames, previous_time)) = self.native_progress
            && rendered == previous_frames
        {
            if now.duration_since(previous_time) >= NATIVE_STALL_TIMEOUT {
                return Err(Error::DeviceInvalidated(
                    "CoreAudio output stopped consuming audio",
                ));
            }
        } else {
            self.native_progress = Some((rendered, now));
        }
        Ok(())
    }

    fn diagnostics(&self) -> GuestAudioDiagnostics {
        let mut diagnostics = self.diagnostics;
        if let Some(native) = &self.native {
            diagnostics.native = Some(native.diagnostics());
        }
        diagnostics.coreaudio_fallback = self.native_fallback;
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
        mut pcm: Vec<f64>,
        frames: usize,
    ) -> Result<xenora_xaudio2::mixer::RenderedAudio<f32>, Error> {
        if frames == 0 || frames > FRAMES_PER_QUANTUM || pcm.len() != frames * 2 {
            return Err(Error::InvalidArg("invalid audio render segment"));
        }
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
        self.output.reap_finished();
        if self.output.native_finishing || self.output.native_failure.is_some() {
            return false;
        }
        // A drain attempt on a device that never started successfully
        // degrades to offline silent pacing below instead of latching;
        // only a started device failing to drain is a mid-stream loss.
        let mut degrade_pending = false;
        if let Some(native) = self.output.native.as_mut() {
            if native.queued_frames() > 0 {
                self.output.native_progress = None;
                let was_started = self.output.native_started;
                let start_ok = was_started || native.start().is_ok();
                let waiting =
                    !drain_expired(&mut self.output.drain_deadline, Instant::now()) && start_ok;
                if waiting {
                    self.output.native_started = true;
                    return true;
                }
                if !was_started && !start_ok {
                    degrade_pending = true;
                } else {
                    self.output
                        .latch_native_failure("CoreAudio output failed to drain");
                    self.output.diagnostics.failures =
                        self.output.diagnostics.failures.saturating_add(1);
                    return false;
                }
            }
            // Keep the idle unit available for a guest that starts another
            // stream. Closing it here could race that stream's Start call.
            if self.output.native_started {
                if native.stop().is_err() {
                    self.output
                        .latch_native_failure("CoreAudio output could not pause");
                    self.output.diagnostics.failures =
                        self.output.diagnostics.failures.saturating_add(1);
                    return false;
                }
                self.output.native_started = false;
            }
        }
        if degrade_pending {
            if let Some(native) = self.output.native.take() {
                self.output.diagnostics.native = Some(native.diagnostics());
                drop(native);
            }
            self.output.degrade_to_offline(
                "CoreAudio output could not start to drain; using offline silent pacing",
            );
            return false;
        }
        self.output.drain_deadline = None;
        self.output.native_progress = None;
        false
    }

    pub(crate) fn finish_output(&mut self) {
        self.output.reap_finished();
        self.output.finish_output();
    }
}

/// Backend selection policy for `XENORA_AUDIO_OUTPUT`.
/// Returns `(native_requested, automatic)`:
/// - unset: prefer native CoreAudio automatically (`(true, true)`); if the
///   device cannot be opened, fall back to offline capture with a recorded
///   diagnostic instead of failing the guest.
/// - `"coreaudio"`: explicit native request; an open failure degrades to
///   offline silent pacing with a recorded diagnostic. Host-device
///   absence is not a guest-visible invalidation (see
///   `accept_open_result`); `DeviceInvalidated` is reserved for loss of
///   a device after a successful start.
/// - `"offline"`: explicit headless capture (deterministic tests).
/// - anything else: invalid argument.
fn resolve_backend(value: Option<&str>) -> Result<(bool, bool), Error> {
    match value {
        None => Ok((true, true)),
        Some("coreaudio") => Ok((true, false)),
        Some("offline") => Ok((false, false)),
        Some(_) => Err(Error::InvalidArg(
            "XENORA_AUDIO_OUTPUT must be offline or coreaudio",
        )),
    }
}

fn drain_expired(deadline: &mut Option<Instant>, now: Instant) -> bool {
    now >= *deadline.get_or_insert_with(|| now + NATIVE_DRAIN_TIMEOUT)
}

impl ServicesState {
    /// Current guest render statistics and optional native ring diagnostics.
    pub fn guest_audio_diagnostics(&self) -> GuestAudioDiagnostics {
        let mut audio = self.xaudio2();
        audio.output.reap_finished();
        audio.output.diagnostics()
    }

    /// Returns and clears the bounded headless capture, in interleaved stereo
    /// at 48 kHz. The same samples are submitted to the opt-in device.
    pub fn take_guest_audio_samples(&self) -> Vec<f32> {
        self.xaudio2().output.capture.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_device_drain_deadline_is_not_extended_by_polling() {
        let mut deadline = None;
        let start = Instant::now();
        assert!(!drain_expired(&mut deadline, start));
        assert!(!drain_expired(
            &mut deadline,
            start + NATIVE_DRAIN_TIMEOUT / 2
        ));
        assert!(drain_expired(&mut deadline, start + NATIVE_DRAIN_TIMEOUT));
        assert!(drain_expired(
            &mut deadline,
            start + NATIVE_DRAIN_TIMEOUT * 2
        ));
    }

    #[test]
    fn backend_selection_prefers_coreaudio_automatically_when_unset() {
        assert_eq!(resolve_backend(None).unwrap(), (true, true));
        assert_eq!(resolve_backend(Some("coreaudio")).unwrap(), (true, false));
        assert_eq!(resolve_backend(Some("offline")).unwrap(), (false, false));
        assert!(matches!(
            resolve_backend(Some("bogus")),
            Err(Error::InvalidArg(_))
        ));
    }

    #[test]
    fn automatic_open_failure_falls_back_to_offline_capture_with_diagnostic() {
        let mut output = GuestAudioOutput {
            device_state: Some(true),
            native_automatic: true,
            ..Default::default()
        };
        output
            .accept_open_result(Err(xenora_audio::AudioError::DeviceUnavailable))
            .unwrap();
        assert_eq!(output.device_state, Some(false));
        assert!(output.native.is_none());
        let diagnostics = output.diagnostics();
        assert_eq!(diagnostics.failures, 1);
        assert_eq!(
            diagnostics.coreaudio_fallback,
            Some("CoreAudio output unavailable; using offline capture")
        );
        // Offline readiness afterwards must not retry the native device.
        assert!(output.ensure_ready().is_ok());
    }

    #[test]
    fn explicit_open_failure_degrades_to_offline_silent_pacing() {
        // Deliberate change from the former pinning expectation
        // (`explicit_open_failure_is_an_error_not_a_fallback`): a missing
        // host device must not latch DeviceInvalidated, destroy the
        // mastering voice, or refuse voice starts. Guests that pace
        // video by audio callbacks (Bink sync-by-audio) stall when
        // SamplesPlayed freezes, so an explicit request now degrades to
        // offline capture exactly like automatic selection, with the
        // louder explicit-request reason recorded. DeviceInvalidated is
        // reserved for a device lost after a successful start, which
        // `native_failure_is_latched_until_a_new_output_session` pins.
        let mut output = GuestAudioOutput {
            device_state: Some(true),
            native_automatic: false,
            ..Default::default()
        };
        output
            .accept_open_result(Err(xenora_audio::AudioError::DeviceUnavailable))
            .unwrap();
        assert_eq!(output.device_state, Some(false));
        assert!(output.native.is_none());
        let diagnostics = output.diagnostics();
        assert_eq!(diagnostics.failures, 1);
        assert_eq!(
            diagnostics.coreaudio_fallback,
            Some(
                "CoreAudio output unavailable (explicit coreaudio request); \
                 using offline silent pacing"
            )
        );
        // No latch: readiness succeeds and rendered quanta keep landing
        // in the capture ring (silent pacing) instead of erroring, so
        // started voices keep advancing on the normal pump schedule.
        assert!(output.ensure_ready().is_ok());
        let pcm = vec![0.0f32; FRAMES_PER_QUANTUM * 2];
        output.submit(&pcm).unwrap();
        assert_eq!(output.diagnostics().mixed_frames, FRAMES_PER_QUANTUM as u64);
        assert_eq!(output.capture.len(), pcm.len());
    }

    #[test]
    fn each_submitted_quantum_counts_one_mixer_block() {
        let mut output = GuestAudioOutput {
            device_state: Some(false),
            ..Default::default()
        };
        let pcm = vec![0.0f32; FRAMES_PER_QUANTUM * 2];
        output.submit(&pcm).unwrap();
        output.submit(&pcm).unwrap();
        let diagnostics = output.diagnostics();
        assert_eq!(diagnostics.mixer_blocks, 2);
        assert_eq!(diagnostics.mixed_frames, 2 * FRAMES_PER_QUANTUM as u64);
    }

    #[test]
    fn native_failure_is_latched_until_a_new_output_session() {
        let mut output = GuestAudioOutput {
            device_state: Some(true),
            ..Default::default()
        };
        output.latch_native_failure("first failure");
        output.latch_native_failure("later failure");
        assert!(matches!(
            output.ensure_ready(),
            Err(Error::DeviceInvalidated("first failure"))
        ));
        assert!(matches!(
            output.ensure_ready(),
            Err(Error::DeviceInvalidated("first failure"))
        ));
        assert!(output.native.is_none());
    }

    #[test]
    fn native_progress_deadline_resets_only_when_frames_are_consumed() {
        let mut output = GuestAudioOutput::default();
        let start = Instant::now();
        assert!(output.observe_native_progress(0, start, true).is_ok());
        let half = start + NATIVE_STALL_TIMEOUT / 2;
        assert!(output.observe_native_progress(0, half, false).is_ok());
        assert!(output.observe_native_progress(1, half, false).is_ok());
        assert!(
            output
                .observe_native_progress(1, start + NATIVE_STALL_TIMEOUT, false)
                .is_ok()
        );
        assert!(matches!(
            output.observe_native_progress(1, half + NATIVE_STALL_TIMEOUT, false),
            Err(Error::DeviceInvalidated(_))
        ));
        let resumed = start + NATIVE_STALL_TIMEOUT * 3;
        assert!(output.observe_native_progress(1, resumed, true).is_ok());
        assert!(
            output
                .observe_native_progress(1, resumed + NATIVE_STALL_TIMEOUT / 2, false)
                .is_ok()
        );
    }
}
