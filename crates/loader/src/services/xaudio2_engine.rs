// SPDX-License-Identifier: GPL-3.0-or-later

//! The IXAudio2 methods of the guest-visible engine object.
//!
//! The thirteen methods of the engine follow the order of the public
//! interface: the three methods of IUnknown, the ten methods of IXAudio2.
//! Every call that names a guest pointer checks it before the core model
//! sees it, and a call that cannot report an error writes nothing.

use super::xaudio2::{
    E_NOINTERFACE, IID_IUNKNOWN, IID_IXAUDIO2, Kind, Method, Object, fault, note_create_refusal,
    read_guid, read_struct, write_pointer, xaudio2_sampled_log,
};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::Win64Args;
use crate::memory::GuestMemory;
use crate::services::ServicesState;
use xenora_xaudio2::WaveFormat;
use xenora_xaudio2::hresult::{E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, XAUDIO2_E_INVALID_CALL};

/// The engine methods of IXAudio2, in the order of the public interface.
pub(crate) const ENGINE_METHODS: [(&str, Method); 13] = [
    ("IXAudio2.QueryInterface", query_interface),
    ("IXAudio2.AddRef", add_ref),
    ("IXAudio2.Release", release),
    ("IXAudio2.RegisterForCallbacks", register_for_callbacks),
    ("IXAudio2.UnregisterForCallbacks", unregister_for_callbacks),
    ("IXAudio2.CreateSourceVoice", create_source_voice),
    ("IXAudio2.CreateSubmixVoice", create_submix_voice),
    ("IXAudio2.CreateMasteringVoice", create_mastering_voice),
    ("IXAudio2.StartEngine", start_engine),
    ("IXAudio2.StopEngine", stop_engine),
    ("IXAudio2.CommitChanges", commit_changes),
    ("IXAudio2.GetPerformanceData", get_performance_data),
    ("IXAudio2.SetDebugConfiguration", set_debug_configuration),
];

/// IXAudio2::QueryInterface.
fn query_interface(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let this = args.rcx;
    let interface = args.rdx;
    let out = args.r8;
    if out == 0 {
        return Ok(E_POINTER as u64);
    }
    // The out-pointer is nulled before the interface is known, so a refused
    // query never leaves a pointer behind.
    if !write_pointer(memory, out, 0) {
        return Ok(E_POINTER as u64);
    }
    let Some(iid) = read_guid(memory, interface) else {
        return Ok(E_POINTER as u64);
    };
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(this) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if iid != IID_IUNKNOWN && iid != IID_IXAUDIO2 {
        return Ok(E_NOINTERFACE as u64);
    }
    let Some(object) = xaudio2.objects.get_mut(&this) else {
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    object.references = object.references.saturating_add(1);
    if !write_pointer(memory, out, this) {
        object.references -= 1;
        return Ok(E_POINTER as u64);
    }
    let _ = engine;
    Ok(S_OK as u64)
}

/// IXAudio2::AddRef.
fn add_ref(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(object) = xaudio2.objects.get_mut(&args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    };
    if object.destroyed {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    }
    object.references = object.references.saturating_add(1);
    Ok(u64::from(object.references))
}

/// IXAudio2::Release.
fn release(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(object) = xaudio2.objects.get(&args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    };
    if object.destroyed || object.kind != Kind::Engine {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    }
    let (engine, references) = (object.engine, object.references);
    if references == 1 {
        if xaudio2.callback_from_thread(cpu.gs_base) {
            xaudio2.diagnostics.invalid_call += 1;
            return Ok(u64::from(references));
        }
        if xaudio2.engine_callback_in_flight(engine) {
            return Err(ExitReason::GuestBlocked);
        }
    }
    let remaining = references.saturating_sub(1);
    xaudio2
        .objects
        .get_mut(&args.rcx)
        .expect("live engine object")
        .references = remaining;
    if remaining == 0 {
        let _ = xaudio2.runtime.release_engine(engine);
        xaudio2.free_objects(memory, engine);
    }
    Ok(u64::from(remaining))
}

/// IXAudio2::RegisterForCallbacks.
///
/// Lifecycle checks come first, preserving XAUDIO2_E_INVALID_CALL
/// precedence: a released engine, or a call from inside a callback
/// (which the public documentation makes XAUDIO2_E_INVALID_CALL),
/// refuses before the null-callback E_INVALIDARG check. A well-formed
/// registration on a live engine records the callback pointer in the
/// loader's runtime state and answers S_OK — replacing the callback
/// previously recorded for this engine, as the real registration does
/// by replacing the current callback set.
///
/// The recorded pointer is delivered by the audio worker through the
/// callback-task machinery (`xaudio2_source`): the core clock emits
/// engine-level `EngineProcessingEvent`s (`crates/xaudio2/src/clock.rs`)
/// once per rendered pass and per-voice `ProcessingEvent`s for source
/// callbacks (`OnBufferEnd` is a source-voice slot). The engine slots
/// delivered are `OnProcessingPassStart` and `OnProcessingPassEnd` for
/// every pass the worker renders, bracketing that pass's voice events,
/// and `OnCriticalError` when an output/render failure requires the
/// engine to be shut down and restarted. Passes are not manufactured
/// for an idle engine with no started voice and no WASAPI stream, so an
/// engine with nothing to render stays silent, matching the worker's
/// existing no-manufactured-callbacks rule. A slot the guest vtable
/// leaves empty is skipped at dispatch.
fn register_for_callbacks(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if xaudio2.callback_from_thread(cpu.gs_base) {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    if args.rdx == 0 {
        return Ok(E_INVALIDARG as u64);
    }
    xaudio2.engine_callbacks.insert(engine, args.rdx);
    Ok(S_OK as u64)
}

/// IXAudio2::UnregisterForCallbacks.
///
/// Void. On a live engine it drops the callback recorded by
/// `RegisterForCallbacks`; a released engine records the refusal.
/// The call is void either way, so only diagnostics distinguish them.
fn unregister_for_callbacks(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    match xaudio2.engine_of(args.rcx) {
        Some(engine) => {
            xaudio2.engine_callbacks.remove(&engine);
        }
        None => xaudio2.diagnostics.invalid_call += 1,
    }
    xaudio2.diagnostics.silent += 1;
    Ok(0)
}

/// IXAudio2::CreateSourceVoice.
fn create_source_voice(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let this = args.rcx;
    let out = args.rdx;
    let format_address = args.r8;
    let flags = args.r9 as u32;
    // Capped entry trace before the stack-argument reads (which fault on
    // an unreadable guest stack by the established service contract), so
    // a creation reached from a guest sound-system open is attributable
    // in the run log even when a later argument faults.
    static TRACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static CREATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let traced = TRACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if traced < 16 {
        eprintln!(
            "[xaudio2] IXAudio2.CreateSourceVoice entry #{traced} this={this:#x} out={out:#x} \
             format={format_address:#x} flags={flags:#x}"
        );
    }
    let max_ratio = f32::from_bits(args.get(4, memory).map_err(fault)? as u32);
    let callback = args.get(5, memory).map_err(fault)?;
    let send_list = args.get(6, memory).map_err(fault)?;
    // The effect chain is read (so an unreadable guest stack faults
    // exactly as the other stack arguments do) and then ignored,
    // exactly as the callback and send list are zeroed for the core
    // below: no effect is modelled, and the reference implementations
    // create the voice regardless of the chain pointer.
    let _effect_chain = args.get(7, memory).map_err(fault)?;
    if out == 0 {
        return Ok(E_POINTER as u64);
    }
    let mut xaudio2 = state.xaudio2();
    xaudio2.diagnostics.voice_creates += 1;
    let Some(engine) = xaudio2.engine_of(this) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if !write_pointer(memory, out, 0) {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if xaudio2.callback_from_thread(cpu.gs_base) {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    let Some(tag) = read_struct::<2>(memory, format_address).map(u16::from_le_bytes) else {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    };
    let mut bytes = [0; WaveFormat::MAX_STRUCTURE_SIZE];
    let header_size = WaveFormat::header_size(tag);
    let header = &mut bytes[..header_size];
    if memory.read_bytes(format_address, header).is_err() {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    let size = match WaveFormat::required_size(header) {
        Ok(size) => size,
        Err(error) => return Ok(error.hresult() as u64),
    };
    if size > header_size
        && memory
            .read_bytes(format_address, &mut bytes[..size])
            .is_err()
    {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    let format = match WaveFormat::parse(&bytes[..size]) {
        Ok(format) => format,
        Err(error) => {
            // Only an unmodelled codec is a not-implemented refusal; a
            // malformed format is an invalid argument. Both are counted
            // under their named counters.
            note_create_refusal(&mut xaudio2.diagnostics, error);
            if xaudio2_sampled_log(&REFUSED) {
                eprintln!(
                    "[xaudio2] CreateSourceVoice refused hr={:#x} ({error}) format_address={format_address:#x}",
                    error.hresult()
                );
            }
            return Ok(error.hresult() as u64);
        }
    };
    if callback != 0 && !super::xaudio2_source::valid_callback(memory, callback) {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    let sends = match xaudio2.read_sends(memory, send_list) {
        Ok(sends) => sends,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            return Ok(error.hresult() as u64);
        }
    };
    let voice = match xaudio2
        .runtime
        .create_source_voice(engine, &format, flags, max_ratio, 0, 0, 0)
    {
        Ok(voice) => voice,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            if xaudio2_sampled_log(&REFUSED) {
                eprintln!(
                    "[xaudio2] CreateSourceVoice refused hr={:#x} ({error}) format={:?} \
                     channels={} sample_rate={} flags={flags:#x} max_ratio={max_ratio} \
                     callback={callback:#x}",
                    error.hresult(),
                    format.format,
                    format.channels,
                    format.sample_rate,
                );
            }
            return Ok(error.hresult() as u64);
        }
    };
    if callback != 0
        && let Err(error) = xaudio2.runtime.set_source_callbacks(voice, true)
    {
        note_create_refusal(&mut xaudio2.diagnostics, error);
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(error.hresult() as u64);
    }
    if let Err(error) = xaudio2.runtime.set_output_voices(voice, sends.as_deref()) {
        note_create_refusal(&mut xaudio2.diagnostics, error);
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(error.hresult() as u64);
    }
    let vtable = xaudio2.source_vtable;
    let Some(address) = xaudio2.allocate(memory, &vtable) else {
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(xenora_xaudio2::hresult::E_OUTOFMEMORY as u64);
    };
    xaudio2.objects.insert(
        address,
        Object {
            kind: Kind::Source,
            engine,
            voice: Some(voice),
            references: 1,
            destroyed: false,
            version: 0,
        },
    );
    if !write_pointer(memory, out, address) {
        xaudio2.objects.remove(&address);
        xaudio2.free(memory, address);
        let _ = xaudio2.runtime.destroy_voice(voice);
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if callback != 0 {
        xaudio2.source_callbacks.insert(voice, callback);
    }
    if xaudio2_sampled_log(&CREATED) {
        eprintln!(
            "[xaudio2] CreateSourceVoice ok voice={address:#x} format={:?} channels={} \
             sample_rate={} block_align={} flags={flags:#x} max_ratio={max_ratio} \
             callback={callback:#x} sends={sends:?}",
            format.format, format.channels, format.sample_rate, format.block_align,
        );
    }
    Ok(S_OK as u64)
}

/// IXAudio2::CreateSubmixVoice.
fn create_submix_voice(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let out = args.rdx;
    let channels = args.r8 as u32;
    let sample_rate = args.r9 as u32;
    // Capped entry trace before the stack-argument reads; see
    // `create_source_voice`.
    static TRACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static CREATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let traced = TRACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if traced < 16 {
        eprintln!(
            "[xaudio2] IXAudio2.CreateSubmixVoice entry #{traced} this={:#x} out={out:#x} \
             channels={channels} sample_rate={sample_rate}",
            args.rcx
        );
    }
    let flags = args.get(4, memory).map_err(fault)? as u32;
    let stage = args.get(5, memory).map_err(fault)? as u32;
    let send_list = args.get(6, memory).map_err(fault)?;
    // The effect chain is read (so an unreadable guest stack faults as
    // the other stack arguments do) and then ignored: no effect is
    // modelled, and the reference implementations create the voice
    // regardless of the chain pointer.
    let _effect_chain = args.get(7, memory).map_err(fault)?;
    let mut xaudio2 = state.xaudio2();
    xaudio2.diagnostics.voice_creates += 1;
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if out == 0 || !write_pointer(memory, out, 0) {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if xaudio2.callback_from_thread(cpu.gs_base) {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    let sends = match xaudio2.read_sends(memory, send_list) {
        Ok(sends) => sends,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            return Ok(error.hresult() as u64);
        }
    };
    let voice = match xaudio2.runtime.create_submix_voice(
        engine,
        channels,
        sample_rate,
        flags,
        stage,
    ) {
        Ok(voice) => voice,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            if xaudio2_sampled_log(&REFUSED) {
                eprintln!(
                    "[xaudio2] CreateSubmixVoice refused hr={:#x} ({error}) \
                         channels={channels} sample_rate={sample_rate} flags={flags:#x} stage={stage}",
                    error.hresult()
                );
            }
            return Ok(error.hresult() as u64);
        }
    };
    if let Err(error) = xaudio2.runtime.set_output_voices(voice, sends.as_deref()) {
        note_create_refusal(&mut xaudio2.diagnostics, error);
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(error.hresult() as u64);
    }
    let vtable = xaudio2.voice_vtable;
    let Some(address) = xaudio2.allocate(memory, &vtable) else {
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(xenora_xaudio2::hresult::E_OUTOFMEMORY as u64);
    };
    xaudio2.objects.insert(
        address,
        Object {
            kind: Kind::Submix,
            engine,
            voice: Some(voice),
            references: 1,
            destroyed: false,
            version: 0,
        },
    );
    if !write_pointer(memory, out, address) {
        xaudio2.objects.remove(&address);
        xaudio2.free(memory, address);
        let _ = xaudio2.runtime.destroy_voice(voice);
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if xaudio2_sampled_log(&CREATED) {
        eprintln!(
            "[xaudio2] CreateSubmixVoice ok voice={address:#x} channels={channels} \
             sample_rate={sample_rate} flags={flags:#x} stage={stage}"
        );
    }
    Ok(S_OK as u64)
}

/// IXAudio2::CreateMasteringVoice.
fn create_mastering_voice(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let this = args.rcx;
    let out = args.rdx;
    let channels = args.r8 as u32;
    let sample_rate = args.r9 as u32;
    // Capped entry trace before the stack-argument reads; see
    // `create_source_voice`. The register arguments name the requested
    // mastering shape a guest sound-system open asks for (for example a
    // channel count outside the modelled mono/stereo/5.1 set).
    static TRACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static CREATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let traced = TRACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if traced < 16 {
        eprintln!(
            "[xaudio2] IXAudio2.CreateMasteringVoice entry #{traced} this={this:#x} out={out:#x} \
             channels={channels} sample_rate={sample_rate}"
        );
    }
    let flags = args.get(4, memory).map_err(fault)? as u32;
    let device = args.get(5, memory).map_err(fault)?;
    let effect_chain = args.get(6, memory).map_err(fault)?;
    let stream_category = args.get(7, memory).map_err(fault)? as u32;
    if out == 0 {
        return Ok(E_POINTER as u64);
    }
    let mut xaudio2 = state.xaudio2();
    xaudio2.diagnostics.voice_creates += 1;
    let Some(engine) = xaudio2.engine_of(this) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if !write_pointer(memory, out, 0) {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if xaudio2.callback_from_thread(cpu.gs_base) {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    }
    let voice = match xaudio2.runtime.create_mastering_voice(
        engine,
        channels,
        sample_rate,
        flags,
        device,
        effect_chain,
        stream_category,
    ) {
        Ok(voice) => voice,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            if xaudio2_sampled_log(&REFUSED) {
                eprintln!(
                    "[xaudio2] CreateMasteringVoice refused hr={:#x} ({error}) \
                     channels={channels} sample_rate={sample_rate} flags={flags:#x} \
                     effect_chain={effect_chain:#x}",
                    error.hresult()
                );
            }
            return Ok(error.hresult() as u64);
        }
    };
    if let Err(error) = xaudio2.prepare_output() {
        note_create_refusal(&mut xaudio2.diagnostics, error);
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(error.hresult() as u64);
    }
    let vtable = xaudio2.mastering_vtable;
    let Some(address) = xaudio2.allocate(memory, &vtable) else {
        let _ = xaudio2.runtime.destroy_voice(voice);
        return Ok(xenora_xaudio2::hresult::E_OUTOFMEMORY as u64);
    };
    xaudio2.objects.insert(
        address,
        Object {
            kind: Kind::Mastering,
            engine,
            voice: Some(voice),
            references: 1,
            destroyed: false,
            version: 0,
        },
    );
    if !write_pointer(memory, out, address) {
        xaudio2.objects.remove(&address);
        xaudio2.free(memory, address);
        let _ = xaudio2.runtime.destroy_voice(voice);
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if xaudio2_sampled_log(&CREATED) {
        let (actual_channels, actual_rate) = xaudio2
            .runtime
            .mastering_format(voice)
            .unwrap_or((channels, sample_rate));
        eprintln!(
            "[xaudio2] CreateMasteringVoice ok voice={address:#x} requested_channels={channels} \
             requested_sample_rate={sample_rate} channels={actual_channels} \
             sample_rate={actual_rate} flags={flags:#x} stream_category={stream_category}"
        );
    }
    Ok(S_OK as u64)
}

/// IXAudio2::StartEngine.
fn start_engine(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    if xaudio2.runtime.mastering_voice(engine).is_ok()
        && let Err(error) = xaudio2.prepare_output()
    {
        return Ok(error.hresult() as u64);
    }
    match xaudio2.runtime.start_engine(engine) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2::StopEngine.
fn stop_engine(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(0);
    };
    let _ = xaudio2.runtime.stop_engine(engine);
    Ok(0)
}

/// IXAudio2::CommitChanges.
fn commit_changes(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let operation_set = args.rdx as u32;
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let start = match xaudio2.runtime.commit_starts_voice(engine, operation_set) {
        Ok(start) => start,
        Err(error) => return Ok(error.hresult() as u64),
    };
    if start && let Err(error) = xaudio2.prepare_output() {
        return Ok(error.hresult() as u64);
    }
    Ok(
        match xaudio2.runtime.commit_changes(engine, operation_set) {
            Ok(()) => S_OK as u64,
            Err(error) => error.hresult() as u64,
        },
    )
}

/// Bytes of an `XAUDIO2_PERFORMANCE_DATA` record: two 64-bit cycle
/// counters followed by twelve 32-bit counters.
const PERFORMANCE_DATA_SIZE: usize = 64;
/// Offset of `TotalSourceVoiceCount` in that record.
const PERFORMANCE_TOTAL_SOURCE_VOICES: usize = 40;
/// Bytes of an `XAUDIO2_DEBUG_CONFIGURATION` record: six 32-bit fields.
const DEBUG_CONFIGURATION_SIZE: usize = 24;

/// IXAudio2::GetPerformanceData.
///
/// Void, so it cannot report an error. With a live engine and a writable
/// record it writes the record: the total source voice count of this
/// engine, which the loader owns exactly, and zeroes for the cycle,
/// latency and glitch counters Xenora does not measure. Leaving the
/// guest record untouched would hand the guest stale stack contents as
/// voice counts. A released engine or an unwritable record writes
/// nothing and records the refusal.
fn get_performance_data(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(engine) = xaudio2.engine_of(args.rcx) else {
        xaudio2.diagnostics.invalid_call += 1;
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    if args.rdx == 0 || memory.check_write(args.rdx, PERFORMANCE_DATA_SIZE).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    }
    let mut bytes = [0u8; PERFORMANCE_DATA_SIZE];
    let total_sources = xaudio2
        .objects
        .values()
        .filter(|object| {
            object.engine == engine && object.kind == Kind::Source && !object.destroyed
        })
        .count();
    bytes[PERFORMANCE_TOTAL_SOURCE_VOICES..PERFORMANCE_TOTAL_SOURCE_VOICES + 4]
        .copy_from_slice(&(total_sources as u32).to_le_bytes());
    if memory.write_bytes(args.rdx, &bytes).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
    Ok(0)
}

/// IXAudio2::SetDebugConfiguration.
///
/// Void. Xenora has no XAudio2 debug logging to configure, and the
/// reserved argument must be null; both refusals are recorded instead of
/// pretending a configuration was applied. A well-formed configuration
/// on a live engine changes no guest-visible state beyond logging.
fn set_debug_configuration(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    if xaudio2.engine_of(args.rcx).is_none() {
        xaudio2.diagnostics.invalid_call += 1;
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    }
    if args.r8 != 0 {
        xaudio2.diagnostics.invalid_call += 1;
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    }
    if args.rdx != 0 && !memory.can_read(args.rdx, DEBUG_CONFIGURATION_SIZE) {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
    Ok(0)
}

#[cfg(test)]
mod callback_performance_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use std::sync::Arc;

    const ENGINE: u64 = 0x1000;
    const SCRATCH: u64 = 0x5000;

    fn setup() -> (Arc<ServicesState>, GuestMemory, CpuState) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        memory
            .map_region(SCRATCH, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        {
            let mut xaudio2 = state.xaudio2();
            let engine = xaudio2.runtime.create_engine(0, 1).unwrap();
            xaudio2.objects.insert(
                ENGINE,
                Object {
                    kind: Kind::Engine,
                    engine,
                    voice: None,
                    references: 1,
                    destroyed: false,
                    version: 0,
                },
            );
        }
        (state, memory, CpuState::new(0, SCRATCH + 0xF00))
    }

    fn args(rcx: u64, rdx: u64, r8: u64) -> Win64Args {
        Win64Args {
            rcx,
            rdx,
            r8,
            r9: 0,
            rsp: SCRATCH + 0xF00,
        }
    }

    #[test]
    fn callback_registration_checks_lifecycle_before_refusing() {
        let (state, mut memory, cpu) = setup();
        assert_eq!(
            register_for_callbacks(&state, &mut memory, &args(0x9999, SCRATCH, 0), &cpu).unwrap(),
            XAUDIO2_E_INVALID_CALL as u64
        );
        assert_eq!(
            register_for_callbacks(&state, &mut memory, &args(ENGINE, 0, 0), &cpu).unwrap(),
            E_INVALIDARG as u64
        );
        // Live engine + non-null callback: accepted, recorded, S_OK.
        assert_eq!(
            register_for_callbacks(&state, &mut memory, &args(ENGINE, SCRATCH, 0), &cpu).unwrap(),
            S_OK as u64
        );
        {
            let xaudio2 = state.xaudio2();
            let engine = xaudio2.engine_of(ENGINE).unwrap();
            assert_eq!(xaudio2.engine_callbacks.get(&engine), Some(&SCRATCH));
        }
        // Re-registration replaces the recorded pointer.
        assert_eq!(
            register_for_callbacks(&state, &mut memory, &args(ENGINE, SCRATCH + 0x100, 0), &cpu)
                .unwrap(),
            S_OK as u64
        );
        {
            let xaudio2 = state.xaudio2();
            let engine = xaudio2.engine_of(ENGINE).unwrap();
            assert_eq!(
                xaudio2.engine_callbacks.get(&engine),
                Some(&(SCRATCH + 0x100))
            );
        }
        // Unregister (void) on the live engine drops the record; a
        // released engine records the refusal and registers nothing.
        unregister_for_callbacks(&state, &mut memory, &args(ENGINE, 0, 0), &cpu).unwrap();
        assert_eq!(
            register_for_callbacks(&state, &mut memory, &args(0x9999, SCRATCH, 0), &cpu).unwrap(),
            XAUDIO2_E_INVALID_CALL as u64
        );
        let xaudio2 = state.xaudio2();
        let engine = xaudio2.engine_of(ENGINE).unwrap();
        assert!(!xaudio2.engine_callbacks.contains_key(&engine));
        assert_eq!(xaudio2.diagnostics.invalid_call, 2);
        assert_eq!(xaudio2.diagnostics.not_implemented, 0);
    }

    #[test]
    fn performance_data_writes_the_record_for_a_live_engine_only() {
        let (state, mut memory, cpu) = setup();
        // Pre-fill with a sentinel the call must overwrite.
        memory.write_bytes(SCRATCH, &[0xAA; 64]).unwrap();
        get_performance_data(&state, &mut memory, &args(ENGINE, SCRATCH, 0), &cpu).unwrap();
        let mut record = [0u8; 64];
        memory.read_bytes(SCRATCH, &mut record).unwrap();
        assert_eq!(record, [0u8; 64], "no source voices exist yet");
        // A released engine writes nothing.
        memory.write_bytes(SCRATCH, &[0xBB; 64]).unwrap();
        get_performance_data(&state, &mut memory, &args(0x9999, SCRATCH, 0), &cpu).unwrap();
        let mut record = [0u8; 64];
        memory.read_bytes(SCRATCH, &mut record).unwrap();
        assert_eq!(record, [0xBB; 64]);
        // An unwritable record writes nothing either.
        assert_eq!(
            get_performance_data(&state, &mut memory, &args(ENGINE, 0x10, 0), &cpu).unwrap(),
            0
        );
        let diagnostics = state.xaudio2().diagnostics;
        assert_eq!(diagnostics.invalid_call, 1);
        assert_eq!(diagnostics.pointer, 1);
    }

    #[test]
    fn mastering_creation_accepts_eight_channels_and_counts_refusals() {
        let (state, mut memory, cpu) = setup();
        // An eight-channel mastering request is inside the documented
        // channel bound: the call creates the voice (the output stage
        // folds the layout to stereo) and writes a live pointer.
        memory.write_bytes(SCRATCH, &[0xAA; 8]).unwrap();
        assert_eq!(
            create_mastering_voice(&state, &mut memory, &args(ENGINE, SCRATCH, 8), &cpu).unwrap(),
            S_OK as u64
        );
        let mut out = [0u8; 8];
        memory.read_bytes(SCRATCH, &mut out).unwrap();
        assert_ne!(out, [0u8; 8]);
        let diagnostics = state.xaudio2().diagnostics;
        assert_eq!(diagnostics.voice_creates, 1);
        assert_eq!(diagnostics.not_implemented, 0);
        assert_eq!(diagnostics.invalid_arg, 0);
        // A channel count past the documented maximum is still an
        // honest refusal: E_INVALIDARG, a nulled out pointer, and the
        // refusal counted under its named counter.
        let (state, mut memory, cpu) = setup();
        memory.write_bytes(SCRATCH, &[0xAA; 8]).unwrap();
        assert_eq!(
            create_mastering_voice(&state, &mut memory, &args(ENGINE, SCRATCH, 65), &cpu).unwrap(),
            E_INVALIDARG as u64
        );
        let mut out = [0u8; 8];
        memory.read_bytes(SCRATCH, &mut out).unwrap();
        assert_eq!(out, [0u8; 8]);
        let diagnostics = state.xaudio2().diagnostics;
        assert_eq!(diagnostics.voice_creates, 1);
        assert_eq!(diagnostics.not_implemented, 0);
        assert_eq!(diagnostics.invalid_arg, 1);
    }
}
