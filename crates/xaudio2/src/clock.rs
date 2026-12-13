// SPDX-License-Identifier: GPL-3.0-or-later

//! The engine clock of the bounded model.
//!
//! The mixer of issue #306 owns the real clock: it reads the buffers a voice
//! queued and moves the sample count of every voice forward. Until that
//! change lands, this module moves the sample count of the started source
//! voices of an engine forward by one quantum when the guest asks a voice for
//! its state. The clock is a stand-in: it produces no audio, it reads no
//! samples and it knows nothing about a device.

use crate::buffer::Event;
use crate::consts::{XAUDIO2_LOOP_INFINITE, XAUDIO2_QUANTUM_DENOMINATOR};
use crate::engine::EngineId;
use crate::hresult::Error;
use crate::mixer::OUTPUT_RATE;
use crate::runtime::Runtime;
use crate::voice::{MAX_PLAYBACK_EVENTS, SourceState, VoiceId, VoiceKind, advance_bounded};

// Every supported binary32 ratio in [2^-10, 2^10] is an integer
// multiple of 2^-33. Even the largest scaled ratio times 200 kHz fits u64.
const RATIO_SCALE: u64 = 1 << 33;
const QUANTUM_SCALE: u64 = RATIO_SCALE * XAUDIO2_QUANTUM_DENOMINATOR as u64;

/// Notifications produced by one synthetic voice processing pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingEvent {
    /// The additional input bytes needed to process the quantum without starvation.
    PassStart(u32),
    /// A playback boundary reached during this pass.
    Playback(Event),
    /// An error processing the supplied buffer.
    VoiceError {
        /// The client context of the affected buffer.
        context: u64,
        /// HRESULT returned to the client.
        error: u32,
    },
    /// End of the processing pass.
    PassEnd,
}

/// Notifications produced by one engine processing pass, as delivered to
/// `IXAudio2EngineCallback`. Unlike [`ProcessingEvent`], which is keyed by
/// voice, these fire once per engine per pass: `OnProcessingPassStart` just
/// before the pass begins, `OnProcessingPassEnd` just after it ends, and
/// `OnCriticalError` when a critical failure requires the engine to be shut
/// down and restarted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineProcessingEvent {
    /// An audio processing pass is about to begin (`OnProcessingPassStart`).
    PassStart,
    /// An audio processing pass has ended (`OnProcessingPassEnd`).
    PassEnd,
    /// A critical error requires the engine to be closed down and restarted
    /// (`OnCriticalError`), carrying the HRESULT of the failure.
    CriticalError(u32),
}

fn scaled_ratio(source: &SourceState) -> u64 {
    (f64::from(source.frequency_ratio) * RATIO_SCALE as f64) as u64
}

fn source_progress(source: &SourceState) -> u64 {
    u64::from(source.format.sample_rate) * scaled_ratio(source) + source.frame_remainder
}

fn bytes_required(source: &SourceState, frames: u32) -> u32 {
    let available = source.queue.iter().fold(0u64, |available, buffer| {
        let loops = if buffer.loops_remaining() {
            if buffer.desc.loop_count == XAUDIO2_LOOP_INFINITE {
                return u64::MAX;
            }
            u64::from(buffer.desc.loop_count - buffer.loops_done)
                * u64::from(buffer.loop_end.unwrap_or(buffer.loop_begin) - buffer.loop_begin)
        } else {
            0
        };
        available.saturating_add(u64::from(buffer.play_end - buffer.cursor) + loops)
    });
    let missing = u64::from(frames).saturating_sub(available) as u32;
    missing
        .div_ceil(source.format.frames_per_block())
        .saturating_mul(u32::from(source.format.block_align))
}

impl Runtime {
    /// Starts the clock of an engine.
    ///
    /// A new engine already runs its clock, so this call only starts a clock
    /// that the guest stopped before.
    pub fn start_engine(&mut self, engine: EngineId) -> Result<(), Error> {
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        state.clock_running = true;
        Ok(())
    }

    /// Stops the clock of an engine.
    ///
    /// A stopped clock leaves every voice where it is: the sample count of a
    /// voice does not move until the guest starts the engine again.
    pub fn stop_engine(&mut self, engine: EngineId) -> Result<(), Error> {
        self.commit_all_operations_now(engine)?;
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        state.clock_running = false;
        state.processing_pass = false;
        Ok(())
    }

    /// Whether the clock of an engine runs.
    pub fn engine_clock_running(&self, engine: EngineId) -> Result<bool, Error> {
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        Ok(state.clock_running)
    }

    /// Advances every started source voice of an engine by one quantum.
    ///
    /// A quantum is a hundredth of a second of the mastering rate of the
    /// engine, which is 480 frames at 48 kHz. The supported mastering rates
    /// divide evenly into these intervals. Each started voice with queued
    /// data advances by its source rate times its frequency ratio per
    /// hundredth of a second. Fractional frames carry across quanta.
    ///
    /// The call reports the quantum in mastering frames, which is how far the
    /// clock of the engine moved. The events the voices reached are not
    /// reported: a voice without a notification callback has nowhere to send
    /// them.
    pub fn advance_engine_clock(&mut self, engine: EngineId) -> Result<u32, Error> {
        self.advance_engine_events(engine)
            .map(|(quantum, _)| quantum)
    }

    /// Reports the beginning of the next 48 kHz render pass without advancing
    /// the clock, so guest callbacks can replenish their queues before playback.
    pub fn engine_pass_starts(
        &self,
        engine: EngineId,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        self.engine_pass_starts_for_frames(
            engine,
            (OUTPUT_RATE / XAUDIO2_QUANTUM_DENOMINATOR) as usize,
        )
    }

    /// Reports bytes required for a device-rate interval, including voices
    /// started between segments of a partially completed processing pass.
    pub fn engine_pass_starts_for_frames(
        &self,
        engine: EngineId,
        device_frames: usize,
    ) -> Result<Vec<(VoiceId, ProcessingEvent)>, Error> {
        let (_, sources) = self.engine_clock_plan(engine)?;
        let mut events = Vec::new();
        for voice in sources {
            let state = self
                .voices
                .get(voice.slot(), voice.generation())
                .ok_or(Error::InvalidCall("the voice handle is no longer valid"))?;
            let VoiceKind::Source(source) = &state.kind else {
                return Err(Error::InvalidCall("the voice is not a source voice"));
            };
            if source.started {
                let frames = self.render_input_requirement(voice, device_frames)?;
                events.push((
                    voice,
                    ProcessingEvent::PassStart(bytes_required(source, frames)),
                ));
            }
        }
        Ok(events)
    }

    /// The engine-level event for the processing pass that is now open, or
    /// an invalid-call error when no pass is active on a running clock.
    pub fn engine_processing_pass_start(
        &self,
        engine: EngineId,
    ) -> Result<EngineProcessingEvent, Error> {
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if !state.clock_running || !state.processing_pass {
            return Err(Error::InvalidCall(
                "the engine has no active processing pass",
            ));
        }
        Ok(EngineProcessingEvent::PassStart)
    }

    /// The engine-level event for the processing pass that is now ending,
    /// or an invalid-call error when no pass is active.
    pub fn engine_processing_pass_end(
        &self,
        engine: EngineId,
    ) -> Result<EngineProcessingEvent, Error> {
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if !state.processing_pass {
            return Err(Error::InvalidCall(
                "the engine has no active processing pass",
            ));
        }
        Ok(EngineProcessingEvent::PassEnd)
    }

    /// The engine-level critical-error event carrying `error`, for a live
    /// engine. A zero code is not an error and is refused. The engine need
    /// not have an open pass: the failure that aborted the pass may already
    /// have closed it.
    pub fn engine_critical_error(
        &self,
        engine: EngineId,
        error: u32,
    ) -> Result<EngineProcessingEvent, Error> {
        if error == 0 {
            return Err(Error::InvalidArg(
                "a critical engine error must carry an HRESULT",
            ));
        }
        self.engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        Ok(EngineProcessingEvent::CriticalError(error))
    }

    fn engine_clock_plan(&self, engine: EngineId) -> Result<(u32, Vec<VoiceId>), Error> {
        let (sources, mastering, running) = {
            let state = self
                .engines
                .get(engine.slot(), engine.generation())
                .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
            (state.sources.clone(), state.mastering, state.clock_running)
        };
        if !running {
            return Ok((0, Vec::new()));
        }
        let Some(mastering) = mastering else {
            return Ok((0, Vec::new()));
        };
        let (_, mastering_rate) = self.mastering_format(mastering)?;
        if mastering_rate == 0 {
            return Ok((0, Vec::new()));
        }
        let quantum = mastering_rate / XAUDIO2_QUANTUM_DENOMINATOR;
        Ok((quantum, sources))
    }

    /// Advances the engine and returns ordered notifications, tagged with the
    /// generation-bearing source voice handle.
    pub fn advance_engine_events(
        &mut self,
        engine: EngineId,
    ) -> Result<(u32, Vec<(VoiceId, ProcessingEvent)>), Error> {
        let (quantum, sources) = self.engine_clock_plan(engine)?;
        let mut events = Vec::new();
        let mut pending = Vec::new();
        for voice in sources {
            let state = self.voice(voice)?;
            let VoiceKind::Source(source) = &state.kind else {
                return Err(Error::InvalidCall("the voice is not a source voice"));
            };
            if !source.started {
                continue;
            }
            let mut source = source.clone();
            let progress = source_progress(&source);
            let frames = (progress / QUANTUM_SCALE) as u32;
            let budget = MAX_PLAYBACK_EVENTS.saturating_sub(events.len());
            if budget < 2 {
                return Err(Error::OutOfMemory("the playback event budget is exhausted"));
            }
            events.push((
                voice,
                ProcessingEvent::PassStart(bytes_required(&source, frames)),
            ));
            if !source.queue.is_empty() {
                source.frame_remainder = progress % QUANTUM_SCALE;
                events.extend(
                    advance_bounded(&mut source, frames, budget - 2)?
                        .into_iter()
                        .map(|event| (voice, ProcessingEvent::Playback(event))),
                );
            }
            events.push((voice, ProcessingEvent::PassEnd));
            pending.push((voice, source));
        }
        // All source states commit together only when the complete pass fits
        // its event budget and every voice remains valid.
        for (voice, source) in pending {
            self.voice_mut(voice)?.kind = VoiceKind::Source(source);
        }
        Ok((quantum, events))
    }
}
