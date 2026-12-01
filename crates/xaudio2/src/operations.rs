// SPDX-License-Identifier: GPL-3.0-or-later

//! Deferred, engine-local operation sets.

use crate::consts::{XAUDIO2_MAX_VOLUME_LEVEL, XAUDIO2_MIN_FREQ_RATIO};
use crate::engine::EngineId;
use crate::hresult::Error;
use crate::runtime::Runtime;
use crate::voice::{Voice, VoiceId, VoiceKind};

const MAX_PENDING_OPERATIONS: usize = 4096;

pub(crate) enum Operation {
    Start(VoiceId, bool),
    ExitLoop(VoiceId),
    Volume(VoiceId, f32),
    Frequency(VoiceId, f32),
    Channels(VoiceId, Vec<f32>),
    Matrix(VoiceId, VoiceId, Vec<f32>),
}

impl Operation {
    fn voice(&self) -> VoiceId {
        match self {
            Self::Start(voice, _)
            | Self::ExitLoop(voice)
            | Self::Volume(voice, _)
            | Self::Frequency(voice, _)
            | Self::Channels(voice, _)
            | Self::Matrix(voice, _, _) => *voice,
        }
    }

    pub(crate) fn references(&self, voice: VoiceId) -> bool {
        self.voice() == voice
            || matches!(self, Self::Matrix(_, destination, _) if *destination == voice)
    }

    pub(crate) fn is_matrix_for(&self, voice: VoiceId) -> bool {
        matches!(self, Self::Matrix(from, _, _) if *from == voice)
    }

    fn callback_immediate(&self) -> bool {
        // OnBufferStart documents synchronous volume/pitch changes. Model
        // channel and send volume controls the same way. Source Start,
        // Stop and ExitLoop are deferred to the following processing pass.
        matches!(
            self,
            Self::Volume(..) | Self::Frequency(..) | Self::Channels(..) | Self::Matrix(..)
        )
    }

    fn validate(&self, state: &Voice) -> Result<(), Error> {
        match self {
            Self::Start(..) | Self::ExitLoop(..) if !matches!(state.kind, VoiceKind::Source(_)) => {
                Err(Error::InvalidCall("the voice is not a source voice"))
            }
            Self::Frequency(_, ratio) => {
                let VoiceKind::Source(source) = &state.kind else {
                    return Err(Error::InvalidCall("the voice is not a source voice"));
                };
                if !ratio.is_finite()
                    || *ratio < XAUDIO2_MIN_FREQ_RATIO
                    || *ratio > source.max_frequency_ratio
                {
                    return Err(Error::InvalidArg("the frequency ratio is out of range"));
                }
                Ok(())
            }
            Self::Volume(_, volume) => validate_gains(core::slice::from_ref(volume)),
            Self::Channels(_, volumes) => {
                if matches!(state.kind, VoiceKind::Mastering(_)) {
                    return Err(Error::InvalidCall(
                        "mastering voices have no per-channel gains",
                    ));
                }
                if volumes.len() != state.channel_volumes.len() {
                    return Err(Error::InvalidArg(
                        "the channel count does not match the voice",
                    ));
                }
                validate_gains(volumes)
            }
            Self::Matrix(_, destination, matrix) => {
                let send = state
                    .sends
                    .iter()
                    .find(|send| send.destination == *destination)
                    .ok_or(Error::InvalidCall("the output send no longer exists"))?;
                if matrix.len() != send.matrix.len() {
                    return Err(Error::InvalidArg(
                        "the output matrix dimensions do not match",
                    ));
                }
                validate_gains(matrix)
            }
            _ => Ok(()),
        }
    }

    fn record_requested(&self, state: &mut Voice) {
        match self {
            Self::Volume(_, volume) => state.requested_volume = *volume,
            Self::Frequency(_, ratio) => {
                if let VoiceKind::Source(source) = &mut state.kind {
                    source.requested_frequency_ratio = *ratio;
                }
            }
            Self::Channels(_, volumes) => state.requested_channel_volumes.clone_from(volumes),
            Self::Matrix(_, destination, matrix) => state
                .sends
                .iter_mut()
                .find(|send| send.destination == *destination)
                .expect("validated send")
                .requested_matrix
                .clone_from(matrix),
            _ => {}
        }
    }

    fn apply(&self, state: &mut Voice) {
        match self {
            Self::Start(_, started) => {
                if let VoiceKind::Source(source) = &mut state.kind {
                    source.started = *started;
                }
            }
            Self::ExitLoop(_) => {
                if let VoiceKind::Source(source) = &mut state.kind
                    && let Some(buffer) = source.queue.front_mut()
                    && let Some(loop_end) = buffer.loop_end
                    && buffer.cursor >= buffer.loop_begin
                    && buffer.cursor < loop_end
                {
                    buffer.exit_loop = true;
                }
            }
            Self::Volume(_, volume) => state.volume = *volume,
            Self::Frequency(_, ratio) => {
                if let VoiceKind::Source(source) = &mut state.kind {
                    source.frequency_ratio = *ratio;
                }
            }
            Self::Channels(_, volumes) => state.channel_volumes.clone_from(volumes),
            Self::Matrix(_, destination, matrix) => state
                .sends
                .iter_mut()
                .find(|send| send.destination == *destination)
                .expect("validated send")
                .matrix
                .clone_from(matrix),
        }
    }
}

fn validate_gains(values: &[f32]) -> Result<(), Error> {
    if values
        .iter()
        .any(|value| !value.is_finite() || value.abs() > XAUDIO2_MAX_VOLUME_LEVEL)
    {
        return Err(Error::InvalidArg("a gain is non-finite or out of range"));
    }
    Ok(())
}

impl Runtime {
    pub(crate) fn voice(&self, voice: VoiceId) -> Result<&Voice, Error> {
        self.voices
            .get(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))
    }

    pub(crate) fn voice_mut(&mut self, voice: VoiceId) -> Result<&mut Voice, Error> {
        self.voices
            .get_mut(voice.slot(), voice.generation())
            .ok_or(Error::InvalidCall("the voice handle is no longer valid"))
    }

    /// Execute a model operation with the callback context of the calling
    /// guest thread. Ordinary callers pass false. This context is restored
    /// before the next guest service call, including during unwinding.
    pub fn with_operation_context<R>(
        &mut self,
        callback: bool,
        operation: impl FnOnce(&mut Runtime) -> R,
    ) -> R {
        let previous = std::mem::replace(&mut self.callback_operation_context, callback);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(self)));
        self.callback_operation_context = previous;
        match result {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    pub(crate) fn schedule(
        &mut self,
        operation: Operation,
        operation_set: u32,
    ) -> Result<(), Error> {
        if operation_set == u32::MAX {
            return Err(Error::InvalidArg("invalid operation set identifier"));
        }
        let voice = operation.voice();
        let state = self.voice(voice)?;
        operation.validate(state)?;
        let engine = state.engine;
        let engine_state = self
            .engines
            .get(engine.slot(), engine.generation())
            .expect("live voice engine");
        let callback_immediate = self.callback_operation_context
            && operation.callback_immediate()
            && engine_state.processing_pass;
        let immediate = !engine_state.clock_running
            || (operation_set == 0
                && (callback_immediate
                    || (!engine_state.processing_pass && engine_state.next_pass.is_empty())));
        if !immediate
            && engine_state.pending.len() + engine_state.next_pass.len() >= MAX_PENDING_OPERATIONS
        {
            return Err(Error::OutOfMemory("too many pending operations"));
        }
        let state = self.voice_mut(voice)?;
        operation.record_requested(state);
        if immediate {
            operation.apply(state);
        } else {
            let engine = self
                .engines
                .get_mut(engine.slot(), engine.generation())
                .expect("live voice engine");
            if operation_set == 0 {
                engine.next_pass.push(operation);
            } else {
                engine.pending.push((operation_set, operation));
            }
        }
        Ok(())
    }

    /// Apply the previously committed next-pass commands and open a new
    /// processing pass. Stopped engines and engines without a mastering
    /// voice have no processing pass, returning false.
    pub fn begin_processing_pass(&mut self, engine: EngineId) -> Result<bool, Error> {
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        if state.processing_pass {
            return Err(Error::InvalidCall(
                "an audio processing pass is already active",
            ));
        }
        if !state.clock_running || state.mastering.is_none() {
            return Ok(false);
        }
        for operation in &state.next_pass {
            operation.validate(self.voice(operation.voice())?)?;
        }
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .expect("validated engine");
        let operations = std::mem::take(&mut state.next_pass);
        state.processing_pass = true;
        for operation in operations {
            operation.apply(self.voice_mut(operation.voice()).expect("validated voice"));
        }
        Ok(true)
    }

    /// Whether this live engine still has an open processing pass.
    /// A stopped or destroyed engine returns false.
    pub fn processing_pass_active(&self, engine: EngineId) -> bool {
        self.engines
            .get(engine.slot(), engine.generation())
            .is_some_and(|state| state.processing_pass && state.clock_running)
    }

    /// Finish an engine processing pass. Commands submitted during the pass
    /// remain queued until the following pass begins.
    pub fn end_processing_pass(&mut self, engine: EngineId) -> Result<(), Error> {
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        state.processing_pass = false;
        Ok(())
    }

    /// Stop a source immediately after a render fault, outside guest
    /// operation scheduling. The failed buffer remains available for
    /// diagnostics or an explicit flush, but pending starts are discarded.
    pub fn stop_failed_source(&mut self, voice: VoiceId) -> Result<(), Error> {
        let state = self.voice_mut(voice)?;
        let engine = state.engine;
        let VoiceKind::Source(source) = &mut state.kind else {
            return Err(Error::InvalidCall("the voice is not a source voice"));
        };
        source.started = false;
        let engine = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .expect("live voice engine");
        let pending_start =
            |operation: &Operation| matches!(operation, Operation::Start(id, true) if *id == voice);
        engine
            .pending
            .retain(|(_, operation)| !pending_start(operation));
        engine
            .next_pass
            .retain(|operation| !pending_start(operation));
        Ok(())
    }

    /// Whether committing this set can start a voice on a running engine.
    pub fn commit_starts_voice(&self, engine: EngineId, operation_set: u32) -> Result<bool, Error> {
        if operation_set == u32::MAX {
            return Err(Error::InvalidArg("invalid operation set identifier"));
        }
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        Ok(state.clock_running
            && state.pending.iter().any(|(set, operation)| {
                (operation_set == 0 || *set == operation_set)
                    && matches!(operation, Operation::Start(_, true))
            }))
    }

    /// Commits a deferred set atomically for the next processing pass, or
    /// applies it immediately if no current or pending pass is involved.
    /// A zero identifier commits all deferred sets in submission order.
    pub fn commit_changes(&mut self, engine: EngineId, operation_set: u32) -> Result<(), Error> {
        if operation_set == u32::MAX {
            return Err(Error::InvalidArg("invalid operation set identifier"));
        }
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        let defer = state.clock_running && (state.processing_pass || !state.next_pass.is_empty());
        for (set, operation) in &state.pending {
            if operation_set == 0 || operation_set == *set {
                operation.validate(self.voice(operation.voice())?)?;
            }
        }
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .expect("validated engine");
        let (selected, remaining): (Vec<_>, Vec<_>) = std::mem::take(&mut state.pending)
            .into_iter()
            .partition(|(set, _)| operation_set == 0 || operation_set == *set);
        state.pending = remaining;
        if defer {
            state
                .next_pass
                .extend(selected.into_iter().map(|(_, operation)| operation));
        } else {
            for (_, operation) in selected {
                operation.apply(self.voice_mut(operation.voice()).expect("validated voice"));
            }
        }
        Ok(())
    }

    /// StopEngine commits both already-committed next-pass commands and
    /// every uncommitted operation set atomically, in that order.
    pub(crate) fn commit_all_operations_now(&mut self, engine: EngineId) -> Result<(), Error> {
        let state = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        for operation in state
            .next_pass
            .iter()
            .chain(state.pending.iter().map(|(_, operation)| operation))
        {
            operation.validate(self.voice(operation.voice())?)?;
        }
        let state = self
            .engines
            .get_mut(engine.slot(), engine.generation())
            .expect("validated engine");
        let mut selected = std::mem::take(&mut state.next_pass);
        selected.extend(
            std::mem::take(&mut state.pending)
                .into_iter()
                .map(|(_, operation)| operation),
        );
        for operation in selected {
            operation.apply(self.voice_mut(operation.voice()).expect("validated voice"));
        }
        Ok(())
    }

    /// Updates the source or submix channel gains, immediately or as a batch.
    pub fn set_channel_volumes(
        &mut self,
        voice: VoiceId,
        volumes: &[f32],
        operation_set: u32,
    ) -> Result<(), Error> {
        if volumes.len() > crate::consts::XAUDIO2_MAX_AUDIO_CHANNELS as usize {
            return Err(Error::InvalidArg("too many channel gains"));
        }
        self.schedule(Operation::Channels(voice, volumes.to_vec()), operation_set)
    }

    /// The committed channel gains used for audio processing.
    pub fn channel_volumes(&self, voice: VoiceId) -> Result<&[f32], Error> {
        let state = self.voice(voice)?;
        if matches!(state.kind, VoiceKind::Mastering(_)) {
            return Err(Error::InvalidCall(
                "mastering voices have no per-channel gains",
            ));
        }
        Ok(&state.channel_volumes)
    }

    /// The most recently requested channel gains, including deferred values.
    pub fn requested_channel_volumes(&self, voice: VoiceId) -> Result<&[f32], Error> {
        self.channel_volumes(voice)?;
        Ok(&self.voice(voice)?.requested_channel_volumes)
    }

    /// Sets a destination-major output matrix for an existing send.
    pub fn set_output_matrix(
        &mut self,
        voice: VoiceId,
        destination: Option<VoiceId>,
        source_channels: u32,
        destination_channels: u32,
        matrix: &[f32],
        operation_set: u32,
    ) -> Result<(), Error> {
        let destination = self.matrix_destination(voice, destination)?;
        if source_channels != self.voice_format(voice)?.0
            || destination_channels != self.voice_format(destination)?.0
            || source_channels
                .checked_mul(destination_channels)
                .map(|count| count as usize)
                != Some(matrix.len())
        {
            return Err(Error::InvalidArg(
                "the output matrix dimensions do not match",
            ));
        }
        self.schedule(
            Operation::Matrix(voice, destination, matrix.to_vec()),
            operation_set,
        )
    }

    /// Most recently requested matrix, including deferred levels.
    pub fn requested_output_matrix(
        &self,
        voice: VoiceId,
        destination: Option<VoiceId>,
        source_channels: u32,
        destination_channels: u32,
    ) -> Result<&[f32], Error> {
        let destination = self.matrix_destination(voice, destination)?;
        if source_channels != self.voice_format(voice)?.0
            || destination_channels != self.voice_format(destination)?.0
        {
            return Err(Error::InvalidArg(
                "the output matrix dimensions do not match",
            ));
        }
        Ok(&self
            .voice(voice)?
            .sends
            .iter()
            .find(|send| send.destination == destination)
            .expect("validated send")
            .requested_matrix)
    }
}
