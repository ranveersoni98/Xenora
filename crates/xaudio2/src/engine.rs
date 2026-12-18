// SPDX-License-Identifier: GPL-3.0-or-later

//! The engine, its handle and the lifetime rules of engines and voices.
//!
//! The module holds the model of one XAudio2 engine and the calls that
//! create and destroy engines and voices. The rules come from the public
//! XAudio2 documentation and are recorded in docs/runtime/xaudio2.md.

use std::collections::VecDeque;

use crate::consts::{
    XAUDIO2_MAX_AUDIO_CHANNELS, XAUDIO2_MAX_FREQ_RATIO, XAUDIO2_MAX_SAMPLE_RATE,
    XAUDIO2_MIN_FREQ_RATIO, XAUDIO2_MIN_SAMPLE_RATE, XAUDIO2_VOICE_MUSIC, XAUDIO2_VOICE_NOPITCH,
    XAUDIO2_VOICE_NOSRC, XAUDIO2_VOICE_USEFILTER, XAUDIO2_XBOX_FLAGS,
};
use crate::format::WaveFormat;
use crate::hresult::Error;
use crate::operations::Operation;
use crate::runtime::Runtime;
use crate::voice::{MasteringState, SourceState, SubmixState, Voice, VoiceId, VoiceKind};
use crate::{MAX_ENGINES, MAX_SOURCE_VOICES};

/// A handle to an engine.
///
/// The handle is a slot number and a generation, so releasing an engine and
/// creating a new one in the same slot leaves the old handle stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EngineId {
    slot: u32,
    generation: u32,
}

impl EngineId {
    /// Builds the handle of the engine in a slot with a generation.
    pub(crate) fn new(slot: u32, generation: u32) -> Self {
        EngineId { slot, generation }
    }

    /// The slot the engine lives in.
    pub(crate) fn slot(&self) -> u32 {
        self.slot
    }

    /// The generation the engine has in its slot.
    pub(crate) fn generation(&self) -> u32 {
        self.generation
    }
}

/// The state of one engine.
pub(crate) struct Engine {
    /// The audio processor the guest asked for.
    #[allow(dead_code)]
    pub processor: u32,
    /// The Xbox creation flags the guest asked for (see
    /// `XAUDIO2_XBOX_FLAGS`); recorded, with no rendering effect here.
    #[allow(dead_code)]
    pub flags: u32,
    /// Whether the engine clock runs. The clock of a real engine runs until
    /// the guest stops it, so a new engine starts with it running.
    pub clock_running: bool,
    /// The mastering voice of the engine, if it has one.
    pub mastering: Option<VoiceId>,
    /// The source voices of the engine.
    pub sources: Vec<VoiceId>,
    pub submixes: Vec<VoiceId>,
    pub pending: Vec<(u32, Operation)>,
    /// Committed commands waiting for the next processing pass.
    pub next_pass: Vec<Operation>,
    pub processing_pass: bool,
    /// Device-rate timeline retained across render spans.
    pub rendered_frames: u64,
    /// Reusable mixer buffers, retained between render intervals so a steady
    /// graph stops allocating per block.
    pub scratch: crate::mixer::RenderScratch,
}

impl Runtime {
    /// Creates an engine.
    ///
    /// Every creation flag is recorded and accepted as a no-op: the
    /// Xbox-only bits in `XAUDIO2_XBOX_FLAGS` select SHAPE sharing and
    /// Game DVR behaviour Xenora does not have, and a console sound
    /// library passes one of them (`0x0400`) when it opens its engine,
    /// so refusing it fails the whole open. The non-Xbox bits (such as
    /// the desktop debug-engine flag) are recorded the same way rather
    /// than refused, matching the reference implementations, which
    /// ignore the flag word. The processor is recorded. The runtime
    /// holds a bounded number of engines.
    pub fn create_engine(&mut self, flags: u32, processor: u32) -> Result<EngineId, Error> {
        if self.engines.live() >= MAX_ENGINES {
            return Err(Error::OutOfMemory("the engine limit is reached"));
        }
        let engine = Engine {
            processor,
            flags,
            clock_running: true,
            mastering: None,
            sources: Vec::new(),
            submixes: Vec::new(),
            pending: Vec::new(),
            next_pass: Vec::new(),
            processing_pass: false,
            rendered_frames: 0,
            scratch: crate::mixer::RenderScratch::default(),
        };
        let (slot, generation) = self.engines.insert(engine);
        Ok(EngineId::new(slot, generation))
    }

    /// Releases an engine and every voice and buffer it owns.
    pub fn release_engine(&mut self, engine: EngineId) -> Result<(), Error> {
        let (sources, submixes, mastering) = {
            let state = self
                .engines
                .get(engine.slot, engine.generation)
                .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
            (
                state.sources.clone(),
                state.submixes.clone(),
                state.mastering,
            )
        };
        for source in sources.into_iter().chain(submixes) {
            self.voices.remove(source.slot());
        }
        if let Some(mastering) = mastering {
            self.voices.remove(mastering.slot());
        }
        self.engines.remove(engine.slot);
        Ok(())
    }

    /// Creates the mastering voice of an engine.
    ///
    /// The argument list follows the public
    /// IXAudio2MasteringVoice::CreateMasteringVoice call, so it is longer
    /// than the usual limit on arguments.
    #[allow(clippy::too_many_arguments)]
    pub fn create_mastering_voice(
        &mut self,
        engine: EngineId,
        channels: u32,
        sample_rate: u32,
        flags: u32,
        device_id: u64,
        effect_chain: u64,
        stream_category: u32,
    ) -> Result<VoiceId, Error> {
        // One synthetic output device exists in this runtime, so any
        // device id is accepted and ignored rather than refused: a
        // guest naming a device must not fail engine boot for a host
        // detail Xenora does not model. Creation flags (Xbox and
        // non-Xbox alike) and the effect chain are likewise recorded
        // no-ops: no effect is modelled, and the reference
        // implementations ignore both arguments, so a guest that opens
        // its mastering voice with either set must not fail the open.
        let _ = (device_id, flags, effect_chain);
        // Zero channels and zero rate ask for the device defaults,
        // stereo at 48 kHz, exactly as the reference implementations
        // map them. Any other channel count inside the documented
        // maximum is accepted; the output stage folds layouts it does
        // not name down to stereo at render time.
        let channels = match channels {
            0 => 2,
            1..=XAUDIO2_MAX_AUDIO_CHANNELS => channels,
            _ => return Err(Error::InvalidArg("the channel count is out of range")),
        };
        // Any rate inside the documented range is accepted, not only
        // multiples of the quantum denominator: the mixer resamples
        // between the source rate, the mastering (bus) rate and the
        // fixed 48 kHz output rate, so no rate needs its own model.
        let sample_rate = match sample_rate {
            0 => 48_000,
            rate if (XAUDIO2_MIN_SAMPLE_RATE..=XAUDIO2_MAX_SAMPLE_RATE).contains(&rate) => rate,
            _ => return Err(Error::InvalidArg("the sample rate is out of range")),
        };
        let engine_state = self
            .engines
            .get_mut(engine.slot, engine.generation)
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if engine_state.mastering.is_some() {
            return Err(Error::InvalidCall(
                "the engine already has a mastering voice",
            ));
        }
        let state = MasteringState {
            channels,
            sample_rate,
            stream_category,
        };
        let (slot, generation) =
            self.voices
                .insert(Voice::new(VoiceKind::Mastering(state), engine, channels));
        let handle = VoiceId::new(slot, generation);
        engine_state.mastering = Some(handle);
        Ok(handle)
    }

    /// Creates a source voice on an engine.
    ///
    /// The argument list follows the public IXAudio2SourceVoice::CreateSourceVoice
    /// call, so it is longer than the usual limit on arguments. The voice
    /// needs a live mastering voice to send to, and the runtime holds a
    /// bounded number of source voices per engine.
    #[allow(clippy::too_many_arguments)]
    pub fn create_source_voice(
        &mut self,
        engine: EngineId,
        format: &WaveFormat,
        flags: u32,
        max_frequency_ratio: f32,
        callback: u64,
        send_list: u64,
        effect_chain: u64,
    ) -> Result<VoiceId, Error> {
        format.validate()?;
        let engine_state = self
            .engines
            .get_mut(engine.slot, engine.generation)
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        let mastering = engine_state
            .mastering
            .ok_or(Error::InvalidCall("the engine has no mastering voice"))?;
        if self
            .voices
            .get(mastering.slot(), mastering.generation())
            .is_none()
        {
            return Err(Error::InvalidCall("the engine has no mastering voice"));
        }
        // `XAUDIO2_VOICE_NOPITCH`, `XAUDIO2_VOICE_NOSRC` and
        // `XAUDIO2_VOICE_USEFILTER` are accepted and recorded (a
        // streaming voice that never pitches or resamples is a
        // documented shape, and movie-sound voices commonly ask for
        // them); the mixer still converts rates and applies no filter,
        // so each flag is honoured by recording it rather than by
        // refusing the voice. MUSIC is documented as unsupported on
        // Windows, and any other bit is not a defined flag at all. The
        // Xbox flags are stripped before these checks: SHAPE use is
        // already impossible here (XMA decoding is refused at format
        // parsing), so they change nothing.
        let flags = flags & !XAUDIO2_XBOX_FLAGS;
        if flags & XAUDIO2_VOICE_MUSIC != 0 {
            return Err(Error::NotImplemented(
                "music source voices are not implemented",
            ));
        }
        if flags & !(XAUDIO2_VOICE_NOPITCH | XAUDIO2_VOICE_NOSRC | XAUDIO2_VOICE_USEFILTER) != 0 {
            return Err(Error::InvalidArg("unknown source voice flags"));
        }
        // The callback, the send list and the effect chain are guest
        // boundary objects the loader layer translates before it calls
        // this core (it passes zeroes here and applies the callback and
        // the sends itself), so the core accepts and ignores them
        // exactly as it ignores the engine flags above: refusing a
        // non-zero chain here would fail a voice the loader has
        // already modelled.
        let _ = (callback, send_list, effect_chain);
        if !max_frequency_ratio.is_finite()
            || max_frequency_ratio < XAUDIO2_MIN_FREQ_RATIO
            || max_frequency_ratio > XAUDIO2_MAX_FREQ_RATIO
        {
            return Err(Error::InvalidArg(
                "the maximum frequency ratio is out of range",
            ));
        }
        if engine_state.sources.len() >= MAX_SOURCE_VOICES {
            return Err(Error::OutOfMemory("the source voice limit is reached"));
        }
        let state = SourceState {
            format: *format,
            max_frequency_ratio,
            frequency_ratio: 1.0f32.min(max_frequency_ratio),
            requested_frequency_ratio: 1.0f32.min(max_frequency_ratio),
            creation_flags: flags,
            started: false,
            samples_played: 0,
            frame_remainder: 0,
            mix_phase: 0,
            mix_rate: crate::mixer::OUTPUT_RATE,
            callbacks_enabled: false,
            pending_advance: 0,
            previous_frame: None,
            queue: VecDeque::new(),
        };
        let (slot, generation) = self.voices.insert(Voice::new(
            VoiceKind::Source(state),
            engine,
            u32::from(format.channels),
        ));
        let handle = VoiceId::new(slot, generation);
        engine_state.sources.push(handle);
        self.set_output_voices(handle, None)?;
        Ok(handle)
    }

    /// Creates a submix voice. The default output is the mastering voice.
    pub fn create_submix_voice(
        &mut self,
        engine: EngineId,
        channels: u32,
        sample_rate: u32,
        flags: u32,
        stage: u32,
    ) -> Result<VoiceId, Error> {
        // As on the engine, every creation flag is accepted and has no
        // rendering effect here (Xbox and non-Xbox bits alike), matching
        // the reference implementations, which ignore the flag word.
        let _ = flags;
        if channels == 0
            || channels > XAUDIO2_MAX_AUDIO_CHANNELS
            || !(XAUDIO2_MIN_SAMPLE_RATE..=XAUDIO2_MAX_SAMPLE_RATE).contains(&sample_rate)
        {
            return Err(Error::InvalidArg("invalid submix format"));
        }
        let state = self
            .engines
            .get_mut(engine.slot, engine.generation)
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if state.mastering.is_none() {
            return Err(Error::InvalidCall("the engine has no mastering voice"));
        }
        if state.submixes.len() >= crate::MAX_SUBMIX_VOICES {
            return Err(Error::OutOfMemory("the submix voice limit is reached"));
        }
        let submix = SubmixState {
            channels,
            sample_rate,
            stage,
        };
        let (slot, generation) =
            self.voices
                .insert(Voice::new(VoiceKind::Submix(submix), engine, channels));
        let handle = VoiceId::new(slot, generation);
        state.submixes.push(handle);
        self.set_output_voices(handle, None)?;
        Ok(handle)
    }

    /// Destroys an unreferenced voice and discards its pending operations.
    pub fn destroy_voice(&mut self, voice: VoiceId) -> Result<(), Error> {
        let state = self
            .voices
            .get(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))?;
        let (engine, mastering) = (state.engine, matches!(state.kind, VoiceKind::Mastering(_)));
        let engine_state = self
            .engines
            .get_mut(engine.slot, engine.generation)
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if mastering && (!engine_state.sources.is_empty() || !engine_state.submixes.is_empty()) {
            return Err(Error::InvalidCall("the engine still has other voices"));
        }
        if self
            .voices
            .values()
            .any(|state| state.sends.iter().any(|send| send.destination == voice))
        {
            return Err(Error::InvalidCall(
                "a live voice still sends to this destination",
            ));
        }
        self.voices.remove(voice.slot());
        engine_state
            .pending
            .retain(|(_, operation)| !operation.references(voice));
        engine_state
            .next_pass
            .retain(|operation| !operation.references(voice));
        if mastering {
            engine_state.mastering = None;
        } else {
            engine_state.sources.retain(|source| *source != voice);
            engine_state.submixes.retain(|submix| *submix != voice);
        }
        Ok(())
    }

    /// The engine a voice belongs to.
    pub fn engine_of(&self, voice: VoiceId) -> Result<EngineId, Error> {
        let state = self
            .voices
            .get(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))?;
        Ok(state.engine)
    }

    /// The channel count and sample rate of a mastering voice.
    pub fn mastering_format(&self, voice: VoiceId) -> Result<(u32, u32), Error> {
        let state = self
            .voices
            .get(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))?;
        match &state.kind {
            VoiceKind::Mastering(mastering) => Ok((mastering.channels, mastering.sample_rate)),
            _ => Err(Error::InvalidCall("the voice is not a mastering voice")),
        }
    }

    /// The creation flags of a voice, for `XAUDIO2_VOICE_DETAILS`. Source
    /// voices report the flags they were created with; mastering and submix
    /// voices have none modelled here and report zero.
    pub fn voice_creation_flags(&self, voice: VoiceId) -> Result<u32, Error> {
        Ok(match &self.voice(voice)?.kind {
            VoiceKind::Source(source) => source.creation_flags,
            VoiceKind::Mastering(_) | VoiceKind::Submix(_) => 0,
        })
    }

    /// The channel count and sample rate of a voice.
    ///
    /// A mastering voice reports the format of the engine it mixes to, and a
    /// source voice the format the guest created it with.
    pub fn voice_format(&self, voice: VoiceId) -> Result<(u32, u32), Error> {
        let state = self
            .voices
            .get(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))?;
        Ok(match &state.kind {
            VoiceKind::Mastering(mastering) => (mastering.channels, mastering.sample_rate),
            VoiceKind::Submix(submix) => (submix.channels, submix.sample_rate),
            VoiceKind::Source(source) => {
                (u32::from(source.format.channels), source.format.sample_rate)
            }
        })
    }
}
