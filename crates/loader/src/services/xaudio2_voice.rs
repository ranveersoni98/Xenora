// SPDX-License-Identifier: GPL-3.0-or-later

//! The voice methods of the guest-visible XAudio2 objects.
//!
//! The voice interfaces of the public API share nineteen methods, and the
//! source voice and the mastering voice add one block each. The vtables are
//! in the order of the public interfaces, and the loader writes them into
//! guest memory when it creates an object.

use super::xaudio2::{Method, fault};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::Win64Args;
use crate::memory::GuestMemory;
use crate::runtime::Call;
use crate::services::ServicesState;
use xenora_xaudio2::hresult::{E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, XAUDIO2_E_INVALID_CALL};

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
    // XAUDIO2_VOICE_DETAILS: the creation flags, the active flags, the
    // channel count and the sample rate of the voice.
    let mut bytes = [0u8; 16];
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

/// IXAudio2Voice::SetEffectChain.
fn set_effect_chain(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::EnableEffect.
fn enable_effect(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::DisableEffect.
fn disable_effect(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::GetEffectState.
fn get_effect_state(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2Voice::SetEffectParameters.
fn set_effect_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::GetEffectParameters.
fn get_effect_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::SetFilterParameters.
fn set_filter_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::GetFilterParameters.
fn get_filter_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2Voice::SetOutputFilterParameters.
fn set_output_filter_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.not_implemented += 1;
    Ok(E_NOTIMPL as u64)
}

/// IXAudio2Voice::GetOutputFilterParameters.
fn get_output_filter_parameters(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    _args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    state.xaudio2().diagnostics.silent += 1;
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
