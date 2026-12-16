// SPDX-License-Identifier: GPL-3.0-or-later

//! The voice methods of the guest-visible XAudio2 objects.
//!
//! The voice interfaces of the public API share nineteen methods, and the
//! source voice and the mastering voice add one block each. The vtables are
//! in the order of the public interfaces, and the loader writes them into
//! guest memory when it creates an object.

use super::xaudio2::{Method, XAudio2, fault};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::Win64Args;
use crate::memory::GuestMemory;
use crate::runtime::Call;
use crate::services::ServicesState;
use xenora_xaudio2::VoiceId;
use xenora_xaudio2::hresult::{E_INVALIDARG, E_POINTER, S_OK, XAUDIO2_E_INVALID_CALL};

/// The voice methods the source voice and the mastering voice share.
pub(crate) const VOICE_METHODS: [(&str, Method); 19] = [
    ("IXAudio2Voice.GetVoiceDetails", get_voice_details),
    ("IXAudio2Voice.SetOutputVoices", set_output_voices),
    ("IXAudio2Voice.SetEffectChain", set_effect_chain),
    ("IXAudio2Voice.EnableEffect", enable_effect),
    ("IXAudio2Voice.DisableEffect", disable_effect),
    ("IXAudio2Voice.GetEffectState", get_effect_state),
    ("IXAudio2Voice.SetEffectParameters", set_effect_parameters),
    ("IXAudio2Voice.GetEffectParameters", get_effect_parameters),
    ("IXAudio2Voice.SetFilterParameters", set_filter_parameters),
    ("IXAudio2Voice.GetFilterParameters", get_filter_parameters),
    (
        "IXAudio2Voice.SetOutputFilterParameters",
        set_output_filter_parameters,
    ),
    (
        "IXAudio2Voice.GetOutputFilterParameters",
        get_output_filter_parameters,
    ),
    ("IXAudio2Voice.SetVolume", set_volume),
    ("IXAudio2Voice.GetVolume", get_volume),
    ("IXAudio2Voice.SetChannelVolumes", set_channel_volumes),
    ("IXAudio2Voice.GetChannelVolumes", get_channel_volumes),
    ("IXAudio2Voice.SetOutputMatrix", set_output_matrix),
    ("IXAudio2Voice.GetOutputMatrix", get_output_matrix),
    ("IXAudio2Voice.DestroyVoice", destroy_voice),
];

/// IXAudio2Voice::GetVoiceDetails.
fn get_voice_details(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.any_voice_of(args.rcx) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    let Ok((channels, sample_rate)) = xaudio2.runtime.voice_format(voice) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    let creation_flags = xaudio2.runtime.voice_creation_flags(voice).unwrap_or(0);
    // XAUDIO2_VOICE_DETAILS: the creation flags, the active flags, the
    // channel count and the sample rate of the voice. The modelled creation
    // flags (NOPITCH/NOSRC) are set for the voice's whole life, so they are
    // also the active flags.
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&creation_flags.to_le_bytes());
    bytes[4..8].copy_from_slice(&creation_flags.to_le_bytes());
    bytes[8..12].copy_from_slice(&channels.to_le_bytes());
    bytes[12..16].copy_from_slice(&sample_rate.to_le_bytes());
    if memory.write_bytes(args.rdx, &bytes).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
    Ok(0)
}

/// IXAudio2Voice::SetOutputVoices.
fn set_output_voices(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(voice) = audio.any_voice_of(args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let sends = match audio.read_sends(memory, args.rdx) {
        Ok(sends) => sends,
        Err(error) => return Ok(error.hresult() as u64),
    };
    Ok(hresult(
        audio.runtime.set_output_voices(voice, sends.as_deref()),
    ))
}

/// Bytes of an `XAUDIO2_FILTER_PARAMETERS` record (type, frequency, Q).
const FILTER_PARAMETERS_SIZE: usize = 12;
/// Bytes of an `XAUDIO2_EFFECT_CHAIN` record on the Windows x64 ABIs
/// (effect count followed by the descriptor array pointer).
const EFFECT_CHAIN_SIZE: usize = 16;
/// Bytes of an `XAUDIO2_EFFECT_STATE` value.
const EFFECT_STATE_SIZE: usize = 4;

/// Resolves the voice a call names, or reports the invalid call instead of
/// answering for a voice the guest no longer owns. Effects and filters are
/// not modelled (see `docs/runtime/xaudio2.md`), so every well-formed call
/// below is accepted as a recorded no-op (S_OK) exactly as the reference
/// implementations answer their effect and filter setters; this keeps a
/// stale or destroyed voice from being masked by that acceptance.
fn live_voice(audio: &mut XAudio2, rcx: u64) -> Option<VoiceId> {
    let voice = audio.any_voice_of(rcx);
    if voice.is_none() {
        audio.diagnostics.invalid_call += 1;
    }
    voice
}

/// Whether a guest range of the given length is mapped and readable.
fn readable(memory: &GuestMemory, pointer: u64, length: usize) -> bool {
    pointer != 0 && memory.can_read(pointer, length)
}

/// Reports E_POINTER for a null or unreadable guest structure.
fn bad_pointer(audio: &mut XAudio2) -> u64 {
    audio.diagnostics.pointer += 1;
    E_POINTER as u64
}

/// IXAudio2Voice::SetEffectChain.
///
/// The chain pointer is optional (null removes the chain), so only a
/// non-null but unreadable record is a pointer error. Calling from inside
/// a voice callback is XAUDIO2_E_INVALID_CALL.
fn set_effect_chain(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if audio.callback_from_thread(cpu.gs_base) {
        audio.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    if args.rdx != 0 && !readable(memory, args.rdx, EFFECT_CHAIN_SIZE) {
        return Ok(bad_pointer(&mut audio));
    }
    Ok(S_OK as u64)
}

/// IXAudio2Voice::EnableEffect.
fn enable_effect(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    Ok(S_OK as u64)
}

/// IXAudio2Voice::DisableEffect.
fn disable_effect(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    Ok(S_OK as u64)
}

/// IXAudio2Voice::GetEffectState.
///
/// This call cannot report an error, and Xenora voices have no effects, so
/// it writes nothing and records the refusal in the silent counter.
fn get_effect_state(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    if live_voice(&mut audio, args.rcx).is_none() || !readable(memory, args.r8, EFFECT_STATE_SIZE) {
        if args.r8 == 0 || !memory.can_read(args.r8, EFFECT_STATE_SIZE) {
            audio.diagnostics.pointer += 1;
        }
        audio.diagnostics.silent += 1;
        return Ok(0);
    }
    audio.diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2Voice::SetEffectParameters.
///
/// The parameter record is the third argument (R8) with its byte size in
/// the fourth (R9); a null, empty or unreadable record is E_POINTER.
fn set_effect_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let size = args.r9 as usize;
    if args.r8 == 0 || size == 0 || !memory.can_read(args.r8, size) {
        return Ok(bad_pointer(&mut audio));
    }
    Ok(S_OK as u64)
}

/// IXAudio2Voice::GetEffectParameters.
///
/// The HRESULT form of the getter answers S_OK as a no-op, as the
/// reference implementations do: Xenora voices have no effects to
/// report parameters for, and no parameters are written.
fn get_effect_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let size = args.r9 as usize;
    if args.r8 == 0 || size == 0 || !memory.can_read(args.r8, size) {
        return Ok(bad_pointer(&mut audio));
    }
    Ok(S_OK as u64)
}

/// IXAudio2Voice::SetFilterParameters.
///
/// Creation accepts the use-filter flag as a recorded no-op, and this
/// setter answers S_OK the same way: a readable record is accepted and
/// no filter is applied, matching the reference implementations.
fn set_filter_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if !readable(memory, args.rdx, FILTER_PARAMETERS_SIZE) {
        return Ok(bad_pointer(&mut audio));
    }
    Ok(S_OK as u64)
}

/// IXAudio2Voice::GetFilterParameters.
///
/// Void getter: with no filter modelled it writes nothing and records the
/// refusal, once the voice and the output record are validated.
fn get_filter_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let valid = live_voice(&mut audio, args.rcx).is_some()
        && readable(memory, args.rdx, FILTER_PARAMETERS_SIZE);
    if !valid && !readable(memory, args.rdx, FILTER_PARAMETERS_SIZE) {
        audio.diagnostics.pointer += 1;
    }
    audio.diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2Voice::SetOutputFilterParameters.
///
/// The destination voice is the second argument and the parameter record
/// the third; both are validated before the unmodelled filter call is
/// accepted as a no-op.
fn set_output_filter_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(_voice) = live_voice(&mut audio, args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if live_voice(&mut audio, args.rdx).is_none() {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    if !readable(memory, args.r8, FILTER_PARAMETERS_SIZE) {
        return Ok(bad_pointer(&mut audio));
    }
    Ok(S_OK as u64)
}

/// IXAudio2Voice::GetOutputFilterParameters.
///
/// Void getter with the same refusal shape as GetFilterParameters.
fn get_output_filter_parameters(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let voice = live_voice(&mut audio, args.rcx);
    let destination = live_voice(&mut audio, args.rdx);
    let valid = voice.is_some()
        && destination.is_some()
        && readable(memory, args.r8, FILTER_PARAMETERS_SIZE);
    if !valid && !readable(memory, args.r8, FILTER_PARAMETERS_SIZE) {
        audio.diagnostics.pointer += 1;
    }
    audio.diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2Voice::SetVolume.
fn set_volume(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    // The volume is the second argument, and the Microsoft x64 convention
    // gives the second argument XMM1.
    let volume = f32::from_bits(Call::new(args, cpu, memory).f32(1)?.0);
    // The operation set is the third argument, and the Microsoft x64
    // convention gives the third argument R8.
    let operation_set = args.r8 as u32;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.any_voice_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2.operation_context(cpu.gs_base, |runtime| {
        runtime.set_volume(voice, volume, operation_set)
    }) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2Voice::GetVolume.
fn get_volume(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.any_voice_of(args.rcx) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    let Ok(volume) = xaudio2.runtime.requested_volume(voice) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    if memory.write_bytes(args.rdx, &volume.to_le_bytes()).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
    Ok(0)
}

/// IXAudio2Voice::SetChannelVolumes.
fn set_channel_volumes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let Some(voice) = audio.any_voice_of(args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let count = args.rdx as u32;
    if audio.runtime.voice_format(voice).map(|format| format.0) != Ok(count) {
        return Ok(E_INVALIDARG as u64);
    }
    let values = match read_floats(memory, args.r8, count as usize) {
        Ok(values) => values,
        Err(hr) => return Ok(hr),
    };
    Ok(hresult(audio.operation_context(cpu.gs_base, |runtime| {
        runtime.set_channel_volumes(voice, &values, args.r9 as u32)
    })))
}

/// IXAudio2Voice::GetChannelVolumes.
fn get_channel_volumes(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut audio = state.xaudio2();
    let success = audio
        .any_voice_of(args.rcx)
        .and_then(|voice| audio.runtime.requested_channel_volumes(voice).ok())
        .filter(|values| values.len() == args.rdx as u32 as usize)
        .is_some_and(|values| write_floats(memory, args.r8, values));
    if !success {
        audio.diagnostics.silent += 1;
    }
    Ok(0)
}

/// IXAudio2Voice::SetOutputMatrix.
fn set_output_matrix(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let pointer = args.get(4, memory).map_err(fault)?;
    let operation_set = args.get(5, memory).map_err(fault)? as u32;
    let source_channels = args.r8 as u32;
    let destination_channels = args.r9 as u32;
    let mut audio = state.xaudio2();
    let Some(voice) = audio.any_voice_of(args.rcx) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let destination = if args.rdx == 0 {
        None
    } else {
        let Some(destination) = audio.any_voice_of(args.rdx) else {
            return Ok(XAUDIO2_E_INVALID_CALL as u64);
        };
        Some(destination)
    };
    if audio
        .runtime
        .requested_output_matrix(voice, destination, source_channels, destination_channels)
        .is_err()
    {
        return Ok(E_INVALIDARG as u64);
    }
    let count = source_channels as usize * destination_channels as usize;
    let values = match read_floats(memory, pointer, count) {
        Ok(values) => values,
        Err(hr) => return Ok(hr),
    };
    Ok(hresult(audio.operation_context(cpu.gs_base, |runtime| {
        runtime.set_output_matrix(
            voice,
            destination,
            source_channels,
            destination_channels,
            &values,
            operation_set,
        )
    })))
}

/// IXAudio2Voice::GetOutputMatrix.
fn get_output_matrix(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let pointer = args.get(4, memory).map_err(fault)?;
    let mut audio = state.xaudio2();
    let source = audio.any_voice_of(args.rcx);
    let destination = if args.rdx == 0 {
        Some(None)
    } else {
        audio.any_voice_of(args.rdx).map(Some)
    };
    let success = source
        .zip(destination)
        .and_then(|(source, destination)| {
            audio
                .runtime
                .requested_output_matrix(source, destination, args.r8 as u32, args.r9 as u32)
                .ok()
        })
        .is_some_and(|values| write_floats(memory, pointer, values));
    if !success {
        audio.diagnostics.silent += 1;
    }
    Ok(0)
}

fn hresult(result: Result<(), xenora_xaudio2::Error>) -> u64 {
    match result {
        Ok(()) => S_OK as u64,
        Err(error) => error.hresult() as u64,
    }
}

fn read_floats(memory: &GuestMemory, pointer: u64, count: usize) -> Result<Vec<f32>, u64> {
    let mut bytes = vec![0; count * 4];
    if pointer == 0 || memory.read_bytes(pointer, &mut bytes).is_err() {
        return Err(E_POINTER as u64);
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|value| f32::from_le_bytes(*value))
        .collect())
}

fn write_floats(memory: &mut GuestMemory, pointer: u64, values: &[f32]) -> bool {
    let bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    pointer != 0 && memory.write_bytes(pointer, &bytes).is_ok()
}

/// IXAudio2Voice::DestroyVoice.
fn destroy_voice(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.any_voice_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    };
    if xaudio2.callback_from_thread(cpu.gs_base) {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    }
    if xaudio2.voice_callback_in_flight(voice) {
        return Err(ExitReason::GuestBlocked);
    }
    if xaudio2.runtime.destroy_voice(voice).is_err() {
        // A mastering voice cannot go while the engine still has source
        // voices. The call writes nothing and records the refusal.
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    }
    xaudio2.source_callbacks.remove(&voice);
    // The guest object stays allocated as a tombstone, so a later call
    // through its vtable is refused instead of touching freed memory.
    if let Some(object) = xaudio2.objects.get_mut(&args.rcx) {
        object.destroyed = true;
        object.voice = None;
    }
    Ok(0)
}

#[cfg(test)]
mod effect_filter_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use crate::services::xaudio2::{Kind, Object};
    use std::sync::Arc;

    const VOICE: u64 = 0x1000;
    const SCRATCH: u64 = 0x5000;

    fn setup() -> (Arc<ServicesState>, GuestMemory, CpuState) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(SCRATCH, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        {
            let mut audio = state.xaudio2();
            let engine = audio.runtime.create_engine(0, 1).unwrap();
            let mastering = audio
                .runtime
                .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 0)
                .unwrap();
            audio.objects.insert(
                VOICE,
                Object {
                    kind: Kind::Mastering,
                    engine,
                    voice: Some(mastering),
                    references: 1,
                    destroyed: false,
                    version: 0,
                },
            );
        }
        (state, memory, CpuState::new(0, SCRATCH + 0xF00))
    }

    fn args(rcx: u64, rdx: u64, r8: u64, r9: u64) -> Win64Args {
        Win64Args {
            rcx,
            rdx,
            r8,
            r9,
            rsp: SCRATCH + 0xF00,
        }
    }

    #[test]
    fn effect_and_filter_setters_validate_voice_then_pointer_then_accept() {
        let (state, mut memory, cpu) = setup();
        // Unknown voice: the invalid call, not the unmodelled feature.
        for result in [
            enable_effect(&state, &mut memory, &args(0x9999, 0, 0, 0), &cpu),
            set_filter_parameters(&state, &mut memory, &args(0x9999, SCRATCH, 0, 0), &cpu),
            set_effect_parameters(&state, &mut memory, &args(0x9999, 0, SCRATCH, 0), &cpu),
        ] {
            assert_eq!(result.unwrap(), XAUDIO2_E_INVALID_CALL as u64);
        }
        // Live voice, null or unreadable records: pointer errors.
        assert_eq!(
            set_filter_parameters(&state, &mut memory, &args(VOICE, 0, 0, 0), &cpu).unwrap(),
            E_POINTER as u64
        );
        assert_eq!(
            set_effect_parameters(&state, &mut memory, &args(VOICE, 0, 0, 4), &cpu).unwrap(),
            E_POINTER as u64
        );
        assert_eq!(
            set_effect_chain(&state, &mut memory, &args(VOICE, 0x10, 0, 0), &cpu).unwrap(),
            E_POINTER as u64
        );
        assert_eq!(
            set_output_filter_parameters(
                &state,
                &mut memory,
                &args(VOICE, 0x9999, SCRATCH, 0),
                &cpu
            )
            .unwrap(),
            XAUDIO2_E_INVALID_CALL as u64
        );
        // Well-formed requests on a live voice: recorded no-ops that
        // answer S_OK, like the reference implementations, and count
        // no refusal.
        for result in [
            enable_effect(&state, &mut memory, &args(VOICE, 0, 0, 0), &cpu),
            disable_effect(&state, &mut memory, &args(VOICE, 0, 0, 0), &cpu),
            set_filter_parameters(&state, &mut memory, &args(VOICE, SCRATCH, 0, 0), &cpu),
            set_effect_parameters(&state, &mut memory, &args(VOICE, 0, SCRATCH, 4), &cpu),
            set_effect_chain(&state, &mut memory, &args(VOICE, 0, 0, 0), &cpu),
            set_output_filter_parameters(
                &state,
                &mut memory,
                &args(VOICE, VOICE, SCRATCH, 0),
                &cpu,
            ),
        ] {
            assert_eq!(result.unwrap(), S_OK as u64);
        }
        let diagnostics = state.xaudio2().diagnostics;
        assert_eq!(diagnostics.not_implemented, 0);
        assert_eq!(diagnostics.pointer, 3);
        assert_eq!(diagnostics.invalid_call, 4);
    }
}
