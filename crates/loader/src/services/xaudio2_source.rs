// SPDX-License-Identifier: GPL-3.0-or-later

//! The source voice methods and the mastering voice method.
//!
//! The source voice adds ten methods to the nineteen the voice interfaces
//! share, and the mastering voice adds one. The vtables follow the order of
//! the public interfaces.

use super::xaudio2::{Kind, MODULE, Method, XAudio2, read_struct};
use crate::cpu::{CpuState, ExitReason};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::Call;
use crate::services::ServicesState;
use crate::services::{events::Waitable, threads::ThreadRequest};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use xenora_xaudio2::clock::ProcessingEvent;
use xenora_xaudio2::consts::XAUDIO2_VOICE_NOSAMPLESPLAYED;
use xenora_xaudio2::hresult::{
    E_NOTIMPL, E_POINTER, S_OK, XAUDIO2_E_DEVICE_INVALIDATED, XAUDIO2_E_INVALID_CALL,
};
use xenora_xaudio2::{BufferDesc, EngineId, Error, Event, VoiceId, VoiceState};

/// The channel mask of a stereo voice: front left and front right.
const SPEAKER_FRONT_LEFT: u32 = 0x1;
/// The channel mask of a mono voice: front center.
const SPEAKER_FRONT_CENTER: u32 = 0x4;

type CallbackMethod =
    fn(&Arc<ServicesState>, &mut GuestMemory, &Win64Args, u64) -> Result<CallbackStart, ExitReason>;
enum SourceMethod {
    Standard(Method),
    Callback(CallbackMethod),
}

const SOURCE_METHODS: [(&str, SourceMethod); 10] = [
    ("IXAudio2SourceVoice.Start", SourceMethod::Standard(start)),
    ("IXAudio2SourceVoice.Stop", SourceMethod::Standard(stop)),
    (
        "IXAudio2SourceVoice.SubmitSourceBuffer",
        SourceMethod::Standard(submit_source_buffer),
    ),
    (
        "IXAudio2SourceVoice.FlushSourceBuffers",
        SourceMethod::Callback(flush_source_buffers),
    ),
    (
        "IXAudio2SourceVoice.Discontinuity",
        SourceMethod::Standard(discontinuity),
    ),
    (
        "IXAudio2SourceVoice.ExitLoop",
        SourceMethod::Standard(exit_loop),
    ),
    (
        "IXAudio2SourceVoice.GetState",
        SourceMethod::Callback(get_state),
    ),
    (
        "IXAudio2SourceVoice.SetFrequencyRatio",
        SourceMethod::Standard(set_frequency_ratio),
    ),
    (
        "IXAudio2SourceVoice.GetFrequencyRatio",
        SourceMethod::Standard(get_frequency_ratio),
    ),
    (
        "IXAudio2SourceVoice.SetSourceSampleRate",
        SourceMethod::Standard(set_source_sample_rate),
    ),
];

pub(crate) fn register_source(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Vec<u64> {
    let owned = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "AudioPump",
        ServiceStatus::Partial,
        move |_, teb, memory, _| start_audio_pump(&owned, teb, memory),
    );
    let index = registry
        .service_index(MODULE, "AudioPump")
        .expect("XAudio2 audio worker");
    state.xaudio2().pump_trampoline = registry.dynamic_trampolines().expose(index);
    SOURCE_METHODS
        .into_iter()
        .map(|(name, method)| {
            let owned = Arc::clone(state);
            match method {
                SourceMethod::Standard(method) => registry.register_with_status(
                    MODULE,
                    name,
                    ServiceStatus::Partial,
                    move |args, cpu, memory| method(&owned, memory, args, cpu),
                ),
                SourceMethod::Callback(method) => registry.register_callback_task(
                    MODULE,
                    name,
                    ServiceStatus::Partial,
                    move |args, teb, memory, _| method(&owned, memory, args, teb),
                ),
            }
            let index = registry
                .service_index(MODULE, name)
                .expect("XAudio2 source method");
            registry.dynamic_trampolines().expose(index)
        })
        .collect()
}

fn callback_entry(memory: &GuestMemory, callback: u64, slot: u64) -> Option<u64> {
    let table = memory.read_u64(callback).ok()?;
    if table == 0 {
        return None;
    }
    let entry = memory.read_u64(table.checked_add(slot * 8)?).ok()?;
    if entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
        return None;
    }
    Some(entry)
}

/// Validates a guest callback object at voice creation.
///
/// Only the object and its vtable pointer (plus the first vtable slot, which
/// every processing pass calls) must be readable. A title may legitimately
/// leave event slots it never expects unfilled — a streaming voice that only
/// refills from `OnBufferEnd` has no use for `OnLoopEnd` — and the public
/// contract documents no creation-time check of every slot. Event dispatch
/// already skips any slot that cannot be called (`callback_entry`), so a
/// partial vtable plays silently instead of refusing the voice outright.
pub(crate) fn valid_callback(memory: &GuestMemory, callback: u64) -> bool {
    if callback == 0 {
        return true;
    }
    let Some(table) = memory.read_u64(callback).ok() else {
        return false;
    };
    table != 0 && memory.read_u64(table).is_ok()
}

// 10ms at the Windows performance-counter rate of 10,000,000 ticks/sec.
const PUMP_INTERVAL: u64 = 100_000;
const PUMP_FRAMES: usize = 480;
const MAX_PASS_EVENTS: usize = 65_536;

// Render one due quantum and retain the original phase of the deadline grid.
// A stalled host must not turn an arbitrarily old deadline into a burst of
// queued audio workers. Skipped deadlines are reported separately from the
// actual CoreAudio ring underruns.
fn next_audio_deadline(deadline: u64, now: u64) -> (u64, u64) {
    let missed = now.saturating_sub(deadline) / PUMP_INTERVAL;
    let advance = PUMP_INTERVAL.saturating_mul(missed.saturating_add(1));
    (deadline.saturating_add(advance), missed)
}

impl ServicesState {
    /// Audio's next deadline participates in the guest scheduler's idle wait.
    pub(crate) fn audio_deadline(&self) -> Option<u64> {
        self.audio_schedule().map(|(deadline, _)| deadline)
    }

    // A device that is still draining needs an idle wake but no render worker.
    fn audio_schedule(&self) -> Option<(u64, bool)> {
        let wasapi_started = self.has_started_wasapi();
        let mut audio = self.xaudio2();
        if audio.pump_worker.is_some() || audio.callback_tasks != 0 {
            return None;
        }
        if audio.pump_trampoline == 0 || !(wasapi_started || audio.runtime.has_started_voices()) {
            audio.pump_deadline = None;
            return audio.quiesce_output().then(|| {
                (
                    self.clock.performance_count().saturating_add(PUMP_INTERVAL),
                    false,
                )
            });
        }
        let now = self.clock.performance_count();
        Some((
            *audio
                .pump_deadline
                .get_or_insert(now.saturating_add(PUMP_INTERVAL)),
            true,
        ))
    }

    /// Enqueue an ordinary scheduled guest thread for a due audio quantum.
    /// No audio device thread can enter guest code or touch guest memory.
    pub(crate) fn schedule_audio_pump(&self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        let Some((deadline, true)) = self.audio_schedule() else {
            return Ok(());
        };
        let now = self.clock.performance_count();
        if now < deadline {
            return Ok(());
        }
        let (next, missed) = next_audio_deadline(deadline, now);
        let trampoline = {
            let mut audio = self.xaudio2();
            audio.pump_deadline = Some(next);
            audio.record_missed_quanta(missed);
            audio.pump_trampoline
        };
        let request = ThreadRequest {
            stack: 0,
            start: trampoline,
            parameter: 0,
            suspended: false,
            reservation: false,
            id_output: 0,
        };
        let handle = self.create_thread(0, memory, &request)?;
        if handle == 0 {
            return Err(ExitReason::MemoryFault(MemoryError::AllocationFailed));
        }
        let (object, _) = self
            .thread_handle(0, handle)
            .map_err(|_| ExitReason::ServiceAbiViolation)?;
        let worker = match *object.lock().expect("audio guest worker") {
            Waitable::Thread { id, .. } => id,
            _ => return Err(ExitReason::ServiceAbiViolation),
        };
        if !self.close_thread_waitable(handle) {
            return Err(ExitReason::ServiceAbiViolation);
        }
        self.xaudio2().pump_worker = Some(worker);
        Ok(())
    }

    /// Scheduler teardown reclaims queued workers even if a budget expired
    /// before their service started, so their reservations must be retired.
    pub(crate) fn detach_audio_pump(&self, continues: bool) {
        let mut audio = self.xaudio2();
        audio.pump_worker = None;
        audio.pump_deadline = None;
        if !continues {
            audio.finish_output();
        }
    }
}

fn start_audio_pump(
    state: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let thread = state.thread_id_of(teb);
    let wasapi_started = state.has_started_wasapi();
    let PreparedPass {
        events,
        render_pass,
        engines,
        result,
    } = {
        let mut audio = state.xaudio2();
        if audio.pump_worker != Some(thread) {
            // The private trampoline is not a guest-callable API.
            return Err(ExitReason::ServiceAbiViolation);
        }
        // A different thread may have entered a flush callback since the
        // scheduler queued this worker. Retain this quantum for the next turn.
        if audio.callback_tasks != 0 {
            audio.pump_worker = None;
            audio.pump_deadline = audio
                .pump_deadline
                .map(|deadline| deadline.saturating_sub(PUMP_INTERVAL));
            return Ok(CallbackStart::Return(0));
        }
        audio.callback_tasks += 1;
        prepare_pass(&mut audio, wasapi_started)
    };
    if result == u64::from(XAUDIO2_E_DEVICE_INVALIDATED) {
        state.stop_wasapi_for_device_failure();
    }
    Ok(begin_task(
        VoiceCallbacks {
            state: Arc::clone(state),
            render_pass,
            pass_engines: engines,
            event_budget: MAX_PASS_EVENTS - events.len(),
            events: events.into(),
            result,
            query: None,
            owns_pump: true,
            teb,
            active_voice: None,
        },
        memory,
    ))
}

fn fail_source_voices(
    audio: &mut XAudio2,
    voices: impl IntoIterator<Item = VoiceId>,
    error: &Error,
    pass_started: bool,
) -> Vec<(VoiceId, ProcessingEvent)> {
    let mut events = Vec::new();
    audio.diagnostics.invalid_call += 1;
    for voice in voices {
        let Ok(state) = audio.runtime.state(voice, 0) else {
            continue;
        };
        if audio.runtime.stop_failed_source(voice).is_err() {
            audio.diagnostics.invalid_call += 1;
            continue;
        }
        events.push((
            voice,
            ProcessingEvent::VoiceError {
                context: state.current_buffer_context,
                error: error.hresult(),
            },
        ));
        if pass_started {
            events.push((voice, ProcessingEvent::PassEnd));
        }
    }
    events
}

struct PreparedPass {
    events: Vec<(VoiceId, ProcessingEvent)>,
    render_pass: Option<RenderPass>,
    engines: Vec<EngineId>,
    result: u64,
}

impl PreparedPass {
    fn empty(result: u64) -> Self {
        Self {
            events: Vec::new(),
            render_pass: None,
            engines: Vec::new(),
            result,
        }
    }
}

fn prepare_pass(audio: &mut XAudio2, wasapi_started: bool) -> PreparedPass {
    let engines = match audio.begin_processing_passes() {
        Ok(engines) => engines,
        Err(error) => {
            audio.diagnostics.invalid_call += 1;
            return PreparedPass::empty(u64::from(error.hresult()));
        }
    };
    let starts = match audio.processing_pass_starts_for(&engines, PUMP_FRAMES) {
        Ok(starts) => starts,
        Err(error) => {
            audio.diagnostics.invalid_call += 1;
            audio.end_processing_passes(engines);
            return PreparedPass::empty(u64::from(error.hresult()));
        }
    };
    if starts.is_empty() && !wasapi_started {
        // Applying next-pass stops may leave no active source. Close the
        // pass without manufacturing a device quantum or callbacks.
        audio.end_processing_passes(engines);
        return PreparedPass::empty(0);
    }
    match audio.prepare_output() {
        Ok(()) => PreparedPass {
            render_pass: Some(RenderPass::new(&starts)),
            events: starts,
            engines,
            result: 0,
        },
        Err(error) => {
            let events = fail_source_voices(
                audio,
                starts.into_iter().map(|(voice, _)| voice),
                &error,
                false,
            );
            audio.end_processing_passes(engines);
            PreparedPass {
                events,
                render_pass: None,
                engines: Vec::new(),
                result: u64::from(error.hresult()),
            }
        }
    }
}

struct RenderPass {
    remaining: usize,
    voices: Vec<VoiceId>,
    seen: HashSet<VoiceId>,
    pcm: Vec<f32>,
}

impl RenderPass {
    fn new(starts: &[(VoiceId, ProcessingEvent)]) -> Self {
        Self {
            remaining: PUMP_FRAMES,
            voices: starts.iter().map(|(voice, _)| *voice).collect(),
            seen: starts.iter().map(|(voice, _)| *voice).collect(),
            pcm: Vec::with_capacity(PUMP_FRAMES * 2),
        }
    }

    fn newly_started(
        &mut self,
        starts: Vec<(VoiceId, ProcessingEvent)>,
    ) -> Vec<(VoiceId, ProcessingEvent)> {
        starts
            .into_iter()
            .filter(|(voice, _)| {
                if self.seen.insert(*voice) {
                    self.voices.push(*voice);
                    true
                } else {
                    false
                }
            })
            .collect()
    }
}

struct VoiceCallbacks {
    state: Arc<ServicesState>,
    events: VecDeque<(VoiceId, ProcessingEvent)>,
    result: u64,
    render_pass: Option<RenderPass>,
    pass_engines: Vec<EngineId>,
    event_budget: usize,
    query: Option<(VoiceId, u64, u32)>,
    owns_pump: bool,
    teb: u64,
    active_voice: Option<VoiceId>,
}

impl Drop for VoiceCallbacks {
    fn drop(&mut self) {
        let mut audio = self.state.xaudio2();
        if let Some(voice) = self.active_voice.take() {
            audio.leave_callback(self.teb, voice);
        }
        audio.end_processing_passes(std::mem::take(&mut self.pass_engines));
        audio.callback_tasks -= 1;
        if self.owns_pump {
            audio.pump_worker = None;
        }
    }
}

impl VoiceCallbacks {
    fn enqueue(&mut self, events: Vec<(VoiceId, ProcessingEvent)>) -> Result<(), Error> {
        self.event_budget =
            self.event_budget
                .checked_sub(events.len())
                .ok_or(Error::OutOfMemory(
                    "the guest audio callback event budget is exhausted",
                ))?;
        self.events.extend(events);
        Ok(())
    }

    fn render_step(&mut self, memory: &GuestMemory) -> Result<(), Error> {
        let remaining = self.render_pass.as_ref().expect("render pass").remaining;
        if remaining == 0 {
            // Settle residual high-ratio source progress without reporting
            // the next unread buffer's start before the next processing pass.
            let finishes = self
                .state
                .xaudio2()
                .finish_render_events(&self.pass_engines)?;
            if !finishes.is_empty() {
                return self.enqueue(finishes);
            }
            let pass = self.render_pass.as_ref().expect("render pass");
            if self.event_budget < pass.voices.len() {
                return Err(Error::OutOfMemory(
                    "the guest audio callback event budget is exhausted",
                ));
            }
            self.state.xaudio2().submit_render_quantum(&pass.pcm)?;
            let pass = self.render_pass.take().expect("render pass");
            let ends = pass
                .voices
                .into_iter()
                .map(|voice| (voice, ProcessingEvent::PassEnd))
                .collect();
            return self.enqueue(ends);
        }
        // A different guest thread may start another source while callbacks
        // execute. It joins the remaining interval with its own pass start.
        let starts = self
            .state
            .xaudio2()
            .processing_pass_starts_for(&self.pass_engines, remaining)?;
        let new_starts = self
            .render_pass
            .as_mut()
            .expect("render pass")
            .newly_started(starts);
        if !new_starts.is_empty() {
            return self.enqueue(new_starts);
        }
        // Notify a buffer's start before any of its bytes can be read. The
        // callback may write the samples, requeue data or change voice state,
        // so the next invocation prepares again after all callbacks retire.
        let starts = self
            .state
            .xaudio2()
            .prepare_render_events(&self.pass_engines)?;
        if !starts.is_empty() {
            return self.enqueue(starts);
        }
        let frames = self
            .state
            .xaudio2()
            .render_segment_limit(&self.pass_engines, remaining)?;
        if frames == 0 || frames > remaining {
            return Err(Error::InvalidCall("invalid audio render segment"));
        }
        // WASAPI has a separate state lock. Drain it before taking the XAudio2
        // lock. The mixer returns boundary events after this segment only;
        // those callbacks finish before the next segment can read memory.
        let pcm = self.state.drain_wasapi_pcm_wide(frames);
        let (mixed, events) =
            self.state
                .xaudio2()
                .render_segment(&self.pass_engines, memory, pcm, frames)?;
        if mixed.len() != frames * 2 {
            return Err(Error::InvalidCall("audio render segment length mismatch"));
        }
        let pass = self.render_pass.as_mut().expect("render pass");
        pass.remaining -= frames;
        pass.pcm.extend(mixed);
        self.enqueue(events)
    }

    fn next(&mut self, memory: &mut GuestMemory) -> CallbackStep {
        if let Some(voice) = self.active_voice.take() {
            self.state.xaudio2().leave_callback(self.teb, voice);
        }
        loop {
            while let Some((voice, event)) = self.events.pop_front() {
                let mut audio = self.state.xaudio2();
                let Some(&callback) = audio.source_callbacks.get(&voice) else {
                    continue;
                };
                let (slot, value, error) = match event {
                    ProcessingEvent::PassStart(bytes) => (0, u64::from(bytes), 0),
                    ProcessingEvent::PassEnd => (1, 0, 0),
                    ProcessingEvent::Playback(Event::StreamEnd) => (2, 0, 0),
                    ProcessingEvent::Playback(Event::BufferStart { context }) => (3, context, 0),
                    ProcessingEvent::Playback(Event::BufferEnd { context }) => (4, context, 0),
                    ProcessingEvent::Playback(Event::LoopEnd { context }) => (5, context, 0),
                    ProcessingEvent::VoiceError { context, error } => {
                        (6, context, u64::from(error))
                    }
                };
                let Some(entry) = callback_entry(memory, callback, slot) else {
                    audio.diagnostics.pointer += 1;
                    continue;
                };
                audio.enter_callback(self.teb, voice);
                self.active_voice = Some(voice);
                return CallbackStep::Call {
                    entry,
                    args: [callback, value, error, 0],
                };
            }
            if self.render_pass.is_some() {
                if let Err(error) = self.render_step(memory) {
                    self.result = u64::from(error.hresult());
                    if matches!(error, Error::DeviceInvalidated(_)) {
                        self.state.stop_wasapi_for_device_failure();
                    }
                    // Stop the pass rather than retry a failed device/render
                    // operation indefinitely. Participants get terminal error
                    // and pass-end notifications even if its event budget ran out.
                    if let Some(pass) = self.render_pass.take() {
                        let events = fail_source_voices(
                            &mut self.state.xaudio2(),
                            pass.voices,
                            &error,
                            true,
                        );
                        self.events.clear();
                        self.events.extend(events);
                    }
                }
                continue;
            }
            let mut audio = self.state.xaudio2();
            audio.end_processing_passes(std::mem::take(&mut self.pass_engines));
            if let Some((voice, out, flags)) = self.query {
                write_voice_state(&mut audio, memory, voice, out, flags);
            }
            return CallbackStep::Return(self.result);
        }
    }
}

impl CallbackTask for VoiceCallbacks {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if teb != self.teb {
            return Err(ExitReason::ServiceAbiViolation);
        }
        Ok(self.next(memory))
    }
}

pub(crate) fn dispatch_events(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    result: u64,
    events: Vec<(VoiceId, ProcessingEvent)>,
    teb: u64,
) -> CallbackStart {
    state.xaudio2().callback_tasks += 1;
    begin_task(
        VoiceCallbacks {
            state: Arc::clone(state),
            event_budget: MAX_PASS_EVENTS - events.len(),
            events: events.into(),
            result,
            render_pass: None,
            pass_engines: Vec::new(),
            query: None,
            owns_pump: false,
            teb,
            active_voice: None,
        },
        memory,
    )
}

fn begin_task(mut task: VoiceCallbacks, memory: &mut GuestMemory) -> CallbackStart {
    match task.next(memory) {
        CallbackStep::Call { entry, args } => CallbackStart::Call {
            task: Box::new(task),
            entry,
            args,
        },
        CallbackStep::Return(result) => CallbackStart::Return(result),
    }
}

/// The methods the mastering voice adds to the shared voice methods.
pub(crate) const MASTERING_METHODS: [(&str, Method); 1] =
    [("IXAudio2MasteringVoice.GetChannelMask", get_channel_mask)];

/// IXAudio2SourceVoice::Start.
fn start(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let flags = args.rdx as u32;
    let operation_set = args.r8 as u32;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    // Validate the same immediate-operation shape before opening the device.
    // A deferred start prepares output when CommitChanges applies it.
    if flags == 0 && operation_set != u32::MAX {
        let engine = xaudio2.objects[&args.rcx].engine;
        let running = match xaudio2.runtime.engine_clock_running(engine) {
            Ok(running) => running,
            Err(error) => return Ok(u64::from(error.hresult())),
        };
        if (operation_set == 0 || !running)
            && xaudio2.runtime.mastering_voice(engine).is_ok()
            && let Err(error) = xaudio2.prepare_output()
        {
            drop(xaudio2);
            if matches!(error, Error::DeviceInvalidated(_)) {
                state.stop_wasapi_for_device_failure();
            }
            return Ok(u64::from(error.hresult()));
        }
    }
    match xaudio2.operation_context(cpu.gs_base, |runtime| {
        runtime.start(voice, flags, operation_set)
    }) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::Stop.
fn stop(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let flags = args.rdx as u32;
    let operation_set = args.r8 as u32;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2.operation_context(cpu.gs_base, |runtime| {
        runtime.stop(voice, flags, operation_set)
    }) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::SubmitSourceBuffer.
fn submit_source_buffer(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let buffer = args.rdx;
    let wma = args.r8;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let Some(bytes) = read_struct::<{ BufferDesc::SIZE }>(memory, buffer) else {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    };
    let desc = BufferDesc::parse(&bytes);
    // The audio range must be mapped and readable when the buffer is
    // submitted. The bytes themselves are named, never copied. These
    // pointer checks precede the WMA refusal so an unreadable buffer is
    // reported as the pointer error it is, not as an unmodelled codec.
    if desc.audio_data == 0 || !memory.can_read(desc.audio_data, desc.audio_bytes as usize) {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    if wma != 0 {
        xaudio2.diagnostics.not_implemented += 1;
        return Ok(E_NOTIMPL as u64);
    }
    match xaudio2.runtime.submit_source_buffer(voice, &desc, wma) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::FlushSourceBuffers.
fn flush_source_buffers(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    args: &Win64Args,
    teb: u64,
) -> Result<CallbackStart, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(CallbackStart::Return(XAUDIO2_E_INVALID_CALL as u64));
    };
    let events = match xaudio2.runtime.flush_source_buffers(voice) {
        Ok(events) => events
            .into_iter()
            .map(|event| (voice, ProcessingEvent::Playback(event)))
            .collect(),
        Err(error) => return Ok(CallbackStart::Return(error.hresult() as u64)),
    };
    drop(xaudio2);
    Ok(dispatch_events(state, memory, S_OK as u64, events, teb))
}

/// IXAudio2SourceVoice::Discontinuity.
///
/// The public contract is that this applies `XAUDIO2_END_OF_STREAM`
/// retroactively to the last buffer in the queue, so the stream-end callback
/// fires when that buffer completes. Streaming sound implementations (the
/// movie-audio refill shape in particular) call this at stream boundaries
/// and treat a failure HRESULT as fatal, so a live source voice accepts the
/// call; a stale or non-source voice is `XAUDIO2_E_INVALID_CALL` first.
fn discontinuity(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2.runtime.discontinuity(voice) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::ExitLoop.
fn exit_loop(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2.operation_context(cpu.gs_base, |runtime| {
        runtime.exit_loop(voice, args.rdx as u32)
    }) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::GetState.
fn get_state(
    state: &Arc<ServicesState>,
    memory: &mut GuestMemory,
    args: &Win64Args,
    teb: u64,
) -> Result<CallbackStart, ExitReason> {
    let out = args.rdx;
    let flags = args.r8 as u32;
    let wasapi_started = state.has_started_wasapi();
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(CallbackStart::Return(0));
    };
    if !matches!(flags, 0 | XAUDIO2_VOICE_NOSAMPLESPLAYED) {
        xaudio2.diagnostics.silent += 1;
        return Ok(CallbackStart::Return(0));
    }
    if out == 0 || memory.check_write(out, VoiceState::SIZE).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
        return Ok(CallbackStart::Return(0));
    }
    // Scheduled audio uses the monotonic clock. An unscheduled compatibility
    // query renders once unless it is itself inside an audio callback.
    if state.hooks.is_attached() || xaudio2.callback_tasks != 0 {
        write_voice_state(&mut xaudio2, memory, voice, out, flags);
        return Ok(CallbackStart::Return(0));
    }
    let PreparedPass {
        events,
        render_pass,
        engines,
        result,
    } = prepare_pass(&mut xaudio2, wasapi_started);
    xaudio2.callback_tasks += 1;
    drop(xaudio2);
    if result == u64::from(XAUDIO2_E_DEVICE_INVALIDATED) {
        state.stop_wasapi_for_device_failure();
    }
    Ok(begin_task(
        VoiceCallbacks {
            state: Arc::clone(state),
            render_pass,
            pass_engines: engines,
            event_budget: MAX_PASS_EVENTS - events.len(),
            events: events.into(),
            result,
            query: Some((voice, out, flags)),
            owns_pump: false,
            teb,
            active_voice: None,
        },
        memory,
    ))
}

fn write_voice_state(
    xaudio2: &mut super::xaudio2::XAudio2,
    memory: &mut GuestMemory,
    voice: VoiceId,
    out: u64,
    flags: u32,
) {
    let Ok(voice_state) = xaudio2.runtime.state(voice, flags) else {
        xaudio2.diagnostics.silent += 1;
        return;
    };
    if memory.write_bytes(out, &voice_state.to_bytes()).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
}

/// IXAudio2SourceVoice::SetFrequencyRatio.
fn set_frequency_ratio(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    cpu: &CpuState,
) -> Result<u64, ExitReason> {
    // The ratio is the second argument, and the Microsoft x64 convention
    // gives the second argument XMM1.
    let ratio = f32::from_bits(Call::new(args, cpu, memory).f32(1)?.0);
    // The operation set is the third argument, and the Microsoft x64
    // convention gives the third argument R8.
    let operation_set = args.r8 as u32;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2.operation_context(cpu.gs_base, |runtime| {
        runtime.set_frequency_ratio(voice, ratio, operation_set)
    }) {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2SourceVoice::GetFrequencyRatio.
fn get_frequency_ratio(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    let Ok(ratio) = xaudio2.runtime.requested_frequency_ratio(voice) else {
        xaudio2.diagnostics.silent += 1;
        return Ok(0);
    };
    if memory.write_bytes(args.rdx, &ratio.to_le_bytes()).is_err() {
        xaudio2.diagnostics.pointer += 1;
        xaudio2.diagnostics.silent += 1;
    }
    Ok(0)
}

/// IXAudio2SourceVoice::SetSourceSampleRate.
fn set_source_sample_rate(
    state: &ServicesState,
    _memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Source) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    match xaudio2
        .runtime
        .set_source_sample_rate(voice, args.rdx as u32)
    {
        Ok(()) => Ok(S_OK as u64),
        Err(error) => Ok(error.hresult() as u64),
    }
}

/// IXAudio2MasteringVoice::GetChannelMask.
fn get_channel_mask(
    state: &ServicesState,
    memory: &mut GuestMemory,
    args: &Win64Args,
    _cpu: &CpuState,
) -> Result<u64, ExitReason> {
    let out = args.rdx;
    let mut xaudio2 = state.xaudio2();
    let Some(voice) = xaudio2.voice_of(args.rcx, Kind::Mastering) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let Ok((channels, _sample_rate)) = xaudio2.runtime.voice_format(voice) else {
        xaudio2.diagnostics.invalid_call += 1;
        return Ok(XAUDIO2_E_INVALID_CALL as u64);
    };
    let mask = match channels {
        1 => SPEAKER_FRONT_CENTER,
        6 => 0x3f, // Front left/right/center, LFE, back left/right.
        _ => SPEAKER_FRONT_LEFT | 0x2,
    };
    if memory.write_bytes(out, &mask.to_le_bytes()).is_err() {
        xaudio2.diagnostics.pointer += 1;
        return Ok(E_POINTER as u64);
    }
    Ok(S_OK as u64)
}

#[cfg(test)]
mod deadline_tests {
    use super::next_audio_deadline;

    #[test]
    fn late_audio_pumps_skip_elapsed_periods_without_drift_or_bursting() {
        assert_eq!(next_audio_deadline(100_000, 100_000), (200_000, 0));
        assert_eq!(next_audio_deadline(100_000, 199_999), (200_000, 0));
        assert_eq!(next_audio_deadline(100_000, 200_000), (300_000, 1));
        assert_eq!(next_audio_deadline(100_000, 470_000), (500_000, 3));
    }
}

#[cfg(test)]
mod discontinuity_submit_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;
    use crate::services::xaudio2::Object;

    const ENGINE: u64 = 0x1000;
    const VOICE: u64 = 0x2000;
    const SCRATCH: u64 = 0x5000;
    const AUDIO: u64 = 0x9000;

    fn setup() -> (Arc<ServicesState>, GuestMemory, CpuState) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        for (address, size) in [(SCRATCH, 0x1000), (AUDIO, 0x1000)] {
            memory
                .map_region(address, size, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        {
            let mut audio = state.xaudio2();
            let engine = audio.runtime.create_engine(0, 1).unwrap();
            let mastering = audio
                .runtime
                .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 0)
                .unwrap();
            audio.objects.insert(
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
            // A stereo PCM16 format at 48000 hertz.
            let mut bytes = [0u8; 18];
            bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
            bytes[4..8].copy_from_slice(&48_000u32.to_le_bytes());
            bytes[8..12].copy_from_slice(&192_000u32.to_le_bytes());
            bytes[12..14].copy_from_slice(&4u16.to_le_bytes());
            bytes[14..16].copy_from_slice(&16u16.to_le_bytes());
            let format = xenora_xaudio2::WaveFormat::parse(&bytes).unwrap();
            let source = audio
                .runtime
                .create_source_voice(engine, &format, 0, 2.0, 0, 0, 0)
                .unwrap();
            let _ = mastering;
            audio.objects.insert(
                VOICE,
                Object {
                    kind: Kind::Source,
                    engine,
                    voice: Some(source),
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
    fn discontinuity_refuses_stale_voices_and_accepts_live_ones() {
        let (state, mut memory, cpu) = setup();
        assert_eq!(
            discontinuity(&state, &mut memory, &args(0x9999, 0, 0), &cpu).unwrap(),
            XAUDIO2_E_INVALID_CALL as u64
        );
        assert_eq!(
            discontinuity(&state, &mut memory, &args(ENGINE, 0, 0), &cpu).unwrap(),
            XAUDIO2_E_INVALID_CALL as u64
        );
        // A live voice with an empty queue accepts the call as a no-op.
        assert_eq!(
            discontinuity(&state, &mut memory, &args(VOICE, 0, 0), &cpu).unwrap(),
            S_OK as u64
        );
        // With a queued buffer the call tags it end-of-stream (verified in
        // the core clock tests); a second call stays accepted.
        let mut buffer = [0u8; 44];
        buffer[4..8].copy_from_slice(&64u32.to_le_bytes());
        buffer[8..16].copy_from_slice(&AUDIO.to_le_bytes());
        memory.write_bytes(SCRATCH, &buffer).unwrap();
        assert_eq!(
            submit_source_buffer(&state, &mut memory, &args(VOICE, SCRATCH, 0), &cpu).unwrap(),
            S_OK as u64
        );
        assert_eq!(
            discontinuity(&state, &mut memory, &args(VOICE, 0, 0), &cpu).unwrap(),
            S_OK as u64
        );
        assert_eq!(
            discontinuity(&state, &mut memory, &args(VOICE, 0, 0), &cpu).unwrap(),
            S_OK as u64
        );
        // The tagged buffer completes with a stream end in the core queue.
        let mut audio = state.xaudio2();
        let voice = audio.voice_of(VOICE, Kind::Source).unwrap();
        audio.runtime.start(voice, 0, 0).unwrap();
        let events = audio.runtime.consume(voice, 32).unwrap();
        assert!(
            matches!(events.last(), Some(Event::StreamEnd)),
            "{events:?}"
        );
    }

    #[test]
    fn callback_validation_accepts_a_partial_vtable() {
        let (_state, mut memory, _cpu) = setup();
        // Null is the documented no-callback shape.
        assert!(valid_callback(&memory, 0));
        // An unreadable object pointer is a pointer error.
        assert!(!valid_callback(&memory, 0x10));
        // A readable object whose vtable holds only the pass-start slot (the
        // rest zero, as a refill-only streaming callback may leave them) is
        // accepted: dispatch skips slots it cannot call.
        memory.write_u64(SCRATCH, SCRATCH + 0x100).unwrap();
        memory.write_u64(SCRATCH + 0x100, AUDIO).unwrap();
        assert!(valid_callback(&memory, SCRATCH));
        // A readable object pointing at an unreadable vtable is refused.
        memory.write_u64(SCRATCH, 0x10).unwrap();
        assert!(!valid_callback(&memory, SCRATCH));
    }

    #[test]
    fn submit_checks_the_buffer_before_refusing_wma() {
        let (state, mut memory, cpu) = setup();
        // An unreadable buffer record wins over the WMA refusal.
        assert_eq!(
            submit_source_buffer(&state, &mut memory, &args(VOICE, 0x10, 0x1234), &cpu).unwrap(),
            E_POINTER as u64
        );
        // A readable record naming readable audio reaches the WMA refusal.
        let mut buffer = [0u8; 44];
        buffer[4..8].copy_from_slice(&64u32.to_le_bytes());
        buffer[8..16].copy_from_slice(&AUDIO.to_le_bytes());
        memory.write_bytes(SCRATCH, &buffer).unwrap();
        assert_eq!(
            submit_source_buffer(&state, &mut memory, &args(VOICE, SCRATCH, 0x1234), &cpu).unwrap(),
            E_NOTIMPL as u64
        );
        assert_eq!(
            submit_source_buffer(&state, &mut memory, &args(VOICE, SCRATCH, 0), &cpu).unwrap(),
            S_OK as u64
        );
    }
}
