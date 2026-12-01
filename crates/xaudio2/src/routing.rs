// SPDX-License-Identifier: GPL-3.0-or-later

//! Validated voice sends and channel mapping.

use crate::hresult::Error;
use crate::runtime::Runtime;
use crate::voice::{Send, VoiceId, VoiceKind};

impl Runtime {
    /// Replaces a source or submix voice's sends. `None` selects the mastering
    /// voice; an explicitly empty list disconnects all output.
    pub fn set_output_voices(
        &mut self,
        voice: VoiceId,
        destinations: Option<&[VoiceId]>,
    ) -> Result<(), Error> {
        let state = self.voice(voice)?;
        if matches!(state.kind, VoiceKind::Mastering(_)) {
            return Err(Error::InvalidCall("mastering voices cannot send"));
        }
        let engine = self
            .engines
            .get(state.engine.slot(), state.engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?;
        let mastering = engine
            .mastering
            .ok_or(Error::InvalidCall("no mastering voice"))?;
        let default = [mastering];
        let destinations = destinations.unwrap_or(&default);
        if destinations.len() > crate::MAX_SENDS {
            return Err(Error::InvalidArg("too many voice sends"));
        }
        let (source_channels, _) = self.voice_format(voice)?;
        let mut sends = Vec::with_capacity(destinations.len());
        let mut output_rate = None;
        for destination in destinations {
            let target = self.voice(*destination)?;
            if target.engine != state.engine || matches!(target.kind, VoiceKind::Source(_)) {
                return Err(Error::InvalidCall(
                    "send destination must be a submix or mastering voice of this engine",
                ));
            }
            if let (VoiceKind::Submix(source), VoiceKind::Submix(target)) =
                (&state.kind, &target.kind)
                && target.stage <= source.stage
            {
                return Err(Error::InvalidCall(
                    "submix sends must go to a later processing stage",
                ));
            }
            if sends
                .iter()
                .any(|send: &Send| send.destination == *destination)
            {
                return Err(Error::InvalidArg("duplicate voice send"));
            }
            let (channels, rate) = self.voice_format(*destination)?;
            if matches!(&state.kind, VoiceKind::Source(source) if source.callbacks_enabled)
                && rate > crate::mixer::OUTPUT_RATE
            {
                return Err(Error::NotImplemented(
                    "callback source destinations above 48 kHz",
                ));
            }
            if output_rate.is_some_and(|previous| previous != rate) {
                return Err(Error::InvalidCall(
                    "all send destinations must have the same input rate",
                ));
            }
            output_rate = Some(rate);
            let matrix = default_matrix(source_channels as usize, channels as usize);
            sends.push(Send {
                destination: *destination,
                requested_matrix: matrix.clone(),
                matrix,
            });
        }
        // Changing sends discards old matrices, including uncommitted ones.
        // Reject this while a matrix operation is pending so a commit can never
        // silently apply its coefficients to a different routing graph.
        if engine
            .pending
            .iter()
            .any(|(_, operation)| operation.is_matrix_for(voice))
            || engine
                .next_pass
                .iter()
                .any(|operation| operation.is_matrix_for(voice))
        {
            return Err(Error::InvalidCall(
                "commit pending output matrices before changing sends",
            ));
        }
        self.voice_mut(voice)?.sends = sends;
        Ok(())
    }

    /// Lists the destinations in send-list order with their committed matrices.
    pub fn output_sends(&self, voice: VoiceId) -> Result<Vec<(VoiceId, &[f32])>, Error> {
        Ok(self
            .voice(voice)?
            .sends
            .iter()
            .map(|send| (send.destination, send.matrix.as_slice()))
            .collect())
    }

    /// Returns the live engine sources in their creation order.
    pub fn source_voices(&self, engine: crate::EngineId) -> Result<&[VoiceId], Error> {
        Ok(&self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?
            .sources)
    }

    /// Returns submixes by processing stage and then creation order.
    pub fn submix_voices(&self, engine: crate::EngineId) -> Result<Vec<VoiceId>, Error> {
        let mut voices = self
            .engines
            .get(engine.slot(), engine.generation())
            .ok_or(Error::InvalidCall("the engine handle is no longer valid"))?
            .submixes
            .clone();
        voices.sort_by_key(
            |voice| match &self.voice(*voice).expect("live submix").kind {
                VoiceKind::Submix(submix) => submix.stage,
                _ => unreachable!("submix list contains only submix voices"),
            },
        );
        Ok(voices)
    }

    /// The mastering destination of a live engine.
    pub fn mastering_voice(&self, engine: crate::EngineId) -> Result<VoiceId, Error> {
        self.engines
            .get(engine.slot(), engine.generation())
            .and_then(|engine| engine.mastering)
            .ok_or(Error::InvalidCall("no mastering voice"))
    }

    pub(crate) fn matrix_destination(
        &self,
        voice: VoiceId,
        destination: Option<VoiceId>,
    ) -> Result<VoiceId, Error> {
        let sends = &self.voice(voice)?.sends;
        let destination = match destination {
            Some(voice) => voice,
            None if sends.len() == 1 => sends[0].destination,
            None => {
                return Err(Error::InvalidCall(
                    "a null destination requires exactly one send",
                ));
            }
        };
        if !sends.iter().any(|send| send.destination == destination) {
            return Err(Error::InvalidCall(
                "the voice does not send to this destination",
            ));
        }
        Ok(destination)
    }
}

// Destination-major order, as documented for SetOutputMatrix. For unequal
// layouts the bounded model chooses conventional fold-down weights; custom
// matrices allow the guest to choose a different mapping.
fn default_matrix(source: usize, destination: usize) -> Vec<f32> {
    let mut matrix = vec![0.0; source * destination];
    if source == 1 && destination >= 2 {
        matrix[0] = 1.0;
        matrix[1] = 1.0;
    } else if destination == 1 && source >= 2 {
        matrix[0] = 0.5;
        matrix[1] = 0.5;
        if source == 6 {
            matrix[2] = core::f32::consts::FRAC_1_SQRT_2;
            matrix[4] = 0.5 * core::f32::consts::FRAC_1_SQRT_2;
            matrix[5] = matrix[4];
        }
    } else {
        for index in 0..source.min(destination) {
            matrix[index * source + index] = 1.0;
        }
        if source == 6 && destination == 2 {
            let gain = core::f32::consts::FRAC_1_SQRT_2;
            matrix[2] = gain;
            matrix[4] = gain;
            matrix[source + 2] = gain;
            matrix[source + 5] = gain;
        }
    }
    matrix
}
