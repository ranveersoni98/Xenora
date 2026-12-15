// SPDX-License-Identifier: GPL-3.0-or-later

//! The guest-visible XAudio2 objects of the loader.
//!
//! The loader owns the guest side of the XAudio2 API: the objects a guest
//! holds a pointer to, the vtables it calls through, and the checks every
//! guest pointer passes before the bounded core model in `crates/xaudio2`
//! sees it. The core model owns the rules; this module owns the boundary.
//!
//! The private module name `xenora_xaudio2.dll` holds the interface
//! methods. It is not a Windows module and not a compatibility claim: the
//! guest never names it. The public module `xaudio2_9.dll` holds the two
//! exports the guest imports.

use crate::cpu::{CpuState, ExitReason};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use crate::services::ServicesState;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use xenora_xaudio2::hresult::{E_POINTER, S_OK};
use xenora_xaudio2::{EngineId, Runtime, VoiceId};

#[path = "xaudio2_audio.rs"]
mod output;

/// The private module the interface methods are registered in.
pub const MODULE: &str = "xenora_xaudio2.dll";

/// E_NOINTERFACE: the interface identifier is not supported.
pub(crate) const E_NOINTERFACE: u32 = 0x8000_4002;

/// IID_IUnknown in the memory order of a Windows GUID.
pub(crate) const IID_IUNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
/// IID_IXAudio2 of XAudio2 2.9 in the memory order of a Windows GUID.
pub(crate) const IID_IXAUDIO2: [u8; 16] = [
    0xcf, 0xe3, 0x02, 0x2b, 0x0b, 0x2e, 0xc3, 0x4e, 0xbe, 0x45, 0x1b, 0x2a, 0x3f, 0xe7, 0x21, 0x0d,
];

/// What a guest object is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// The engine object of IXAudio2.
    Engine,
    /// A source voice.
    Source,
    /// A mastering voice.
    Mastering,
    /// A submix voice.
    Submix,
}

/// One guest object: the engine or one of its voices.
pub(crate) struct Object {
    /// What the object is.
    pub kind: Kind,
    /// The engine the object belongs to.
    pub engine: EngineId,
    /// The voice the object is, when it is a voice.
    pub voice: Option<VoiceId>,
    /// The number of references the guest holds.
    pub references: u32,
    /// Whether the guest destroyed the object.
    pub destroyed: bool,
    /// The version argument of XAudio2CreateWithVersionInfo, zero when the
    /// guest called XAudio2Create.
    pub version: u32,
}

/// The counters of the calls the loader refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diagnostics {
    /// Calls that reported E_NOTIMPL.
    pub not_implemented: u64,
    /// Calls that reported E_POINTER.
    pub pointer: u64,
    /// Calls that reported XAUDIO2_E_INVALID_CALL.
    pub invalid_call: u64,
    /// Calls that reported E_INVALIDARG.
    pub invalid_arg: u64,
    /// Calls that wrote nothing because they cannot report an error.
    pub silent: u64,
    /// `XAudio2Create`/`XAudio2CreateWithVersionInfo` entries reached.
    pub creates: u64,
    /// `CreateSourceVoice`/`CreateSubmixVoice`/`CreateMasteringVoice`
    /// entries that passed the stack-argument reads, counted whether the
    /// creation then succeeded or reported an HRESULT.
    pub voice_creates: u64,
}

/// The XAudio2 objects one guest process owns.
pub(crate) struct XAudio2 {
    /// The bounded core model.
    pub runtime: Runtime,
    /// The guest objects, by guest address.
    pub objects: BTreeMap<u64, Object>,
    /// The private heap the guest objects live in.
    pub heap: Option<u64>,
    /// The guest addresses of the IXAudio2 methods.
    pub engine_vtable: [u64; 13],
    /// The guest addresses of the IXAudio2Voice methods.
    pub voice_vtable: [u64; 19],
    /// The guest addresses of the IXAudio2SourceVoice methods.
    pub source_vtable: [u64; 29],
    /// The guest addresses of the IXAudio2MasteringVoice methods.
    pub mastering_vtable: [u64; 20],
    /// The counters of the calls the loader refused.
    pub diagnostics: Diagnostics,
    pub(crate) callback_tasks: usize,
    callback_threads: BTreeMap<u64, usize>,
    callback_voices: HashMap<VoiceId, usize>,
    /// Engines whose `IXAudio2EngineCallback` is executing, by live engine
    /// generation. Engine callbacks have no voice, so they are tracked
    /// separately from `callback_voices`; the thread depth is shared.
    callback_engines: HashMap<EngineId, usize>,
    // Guest callback pointers keyed by the live generation of each source.
    pub(crate) source_callbacks: HashMap<VoiceId, u64>,
    /// IXAudio2EngineCallback pointers keyed by engine generation
    /// (`RegisterForCallbacks`). The audio worker delivers the engine
    /// processing-pass events of the core clock through these pointers
    /// (see `xaudio2_source`). Cleared on unregister and on engine
    /// release (`free_objects`).
    pub(crate) engine_callbacks: HashMap<EngineId, u64>,
    pub(crate) output: output::GuestAudioOutput,
    /// Hidden guest worker service used by the scheduler's audio clock.
    pub(crate) pump_trampoline: u64,
    /// Deadline in 100ns performance-counter ticks for the next quantum.
    pub(crate) pump_deadline: Option<u64>,
    /// Guest thread ID reserved for the queued or running audio worker.
    pub(crate) pump_worker: Option<u32>,
}

impl Default for XAudio2 {
    fn default() -> Self {
        Self {
            runtime: Runtime::new(),
            objects: BTreeMap::new(),
            heap: None,
            engine_vtable: [0; 13],
            voice_vtable: [0; 19],
            source_vtable: [0; 29],
            mastering_vtable: [0; 20],
            diagnostics: Diagnostics::default(),
            callback_tasks: 0,
            callback_threads: BTreeMap::new(),
            callback_voices: HashMap::new(),
            callback_engines: HashMap::new(),
            source_callbacks: HashMap::new(),
            engine_callbacks: HashMap::new(),
            output: output::GuestAudioOutput::default(),
            pump_trampoline: 0,
            pump_deadline: None,
            pump_worker: None,
        }
    }
}

impl XAudio2 {
    /// Whether a guest thread is currently running voice callback code.
    pub(crate) fn callback_from_thread(&self, teb: u64) -> bool {
        self.callback_threads.contains_key(&teb)
    }

    /// Apply operation-set timing according to the calling guest thread.
    pub(crate) fn operation_context<R>(
        &mut self,
        teb: u64,
        operation: impl FnOnce(&mut Runtime) -> R,
    ) -> R {
        let callback = self.callback_from_thread(teb);
        self.runtime.with_operation_context(callback, operation)
    }

    /// A voice cannot be destroyed while any of its callbacks is executing.
    pub(crate) fn voice_callback_in_flight(&self, voice: VoiceId) -> bool {
        self.callback_voices.contains_key(&voice)
    }

    /// Releasing an engine cannot tear down an executing source or engine
    /// callback of that engine.
    pub(crate) fn engine_callback_in_flight(&self, engine: EngineId) -> bool {
        self.callback_engines.contains_key(&engine)
            || self.objects.values().any(|object| {
                object.engine == engine
                    && object
                        .voice
                        .is_some_and(|voice| self.voice_callback_in_flight(voice))
            })
    }

    pub(crate) fn enter_callback(&mut self, teb: u64, voice: VoiceId) {
        *self.callback_threads.entry(teb).or_default() += 1;
        *self.callback_voices.entry(voice).or_default() += 1;
    }

    /// Marks the calling thread as running an engine callback, so the
    /// in-callback refusals (registration, creation, destruction) apply to
    /// `IXAudio2EngineCallback` invocations exactly as to voice callbacks.
    pub(crate) fn enter_engine_callback(&mut self, teb: u64, engine: EngineId) {
        *self.callback_threads.entry(teb).or_default() += 1;
        *self.callback_engines.entry(engine).or_default() += 1;
    }

    pub(crate) fn leave_callback(&mut self, teb: u64, voice: VoiceId) {
        self.leave_callback_thread(teb);
        if let Some(depth) = self.callback_voices.get_mut(&voice) {
            // Saturating: a late or repeated leave (for example a callback
            // task dropped after `free_objects` purged its entry) must not
            // underflow to a huge depth that stays "in flight" forever and
            // permanently blocks voice/engine teardown.
            *depth = depth.saturating_sub(1);
            if *depth == 0 {
                self.callback_voices.remove(&voice);
            }
        }
    }

    pub(crate) fn leave_engine_callback(&mut self, teb: u64, engine: EngineId) {
        self.leave_callback_thread(teb);
        if let Some(depth) = self.callback_engines.get_mut(&engine) {
            *depth = depth.saturating_sub(1);
            if *depth == 0 {
                self.callback_engines.remove(&engine);
            }
        }
    }

    fn leave_callback_thread(&mut self, teb: u64) {
        if let Some(depth) = self.callback_threads.get_mut(&teb) {
            *depth = depth.saturating_sub(1);
            if *depth == 0 {
                self.callback_threads.remove(&teb);
            }
        }
    }

    /// The engine a guest object belongs to, when the guest owns one.
    pub(crate) fn engine_of(&self, address: u64) -> Option<EngineId> {
        let object = self.objects.get(&address)?;
        if object.destroyed || object.kind != Kind::Engine {
            return None;
        }
        Some(object.engine)
    }

    /// The voice a guest object is, when the guest owns a live voice there.
    pub(crate) fn voice_of(&self, address: u64, kind: Kind) -> Option<VoiceId> {
        let object = self.objects.get(&address)?;
        if object.destroyed || object.kind != kind {
            return None;
        }
        object.voice
    }

    /// The voice a guest object is, when it is a voice of any kind.
    pub(crate) fn any_voice_of(&self, address: u64) -> Option<VoiceId> {
        let object = self.objects.get(&address)?;
        if object.destroyed || object.kind == Kind::Engine {
            return None;
        }
        object.voice
    }

    /// Reads a packed XAUDIO2_VOICE_SENDS and resolves each live destination.
    pub(crate) fn read_sends(
        &self,
        memory: &GuestMemory,
        address: u64,
    ) -> Result<Option<Vec<VoiceId>>, xenora_xaudio2::Error> {
        use xenora_xaudio2::Error;
        if address == 0 {
            return Ok(None);
        }
        let list = read_struct::<12>(memory, address).ok_or(Error::Pointer("invalid send list"))?;
        let count = u32::from_le_bytes(list[..4].try_into().expect("four bytes")) as usize;
        let descriptors = u64::from_le_bytes(list[4..].try_into().expect("eight bytes"));
        if count > xenora_xaudio2::MAX_SENDS {
            return Err(Error::InvalidArg("too many voice sends"));
        }
        if count == 0 {
            return Ok(Some(Vec::new()));
        }
        if descriptors == 0 {
            return Err(Error::Pointer("null send descriptors"));
        }
        let mut bytes = vec![0; count * 12];
        memory
            .read_bytes(descriptors, &mut bytes)
            .map_err(|_| Error::Pointer("invalid send descriptors"))?;
        let mut destinations = Vec::with_capacity(count);
        for descriptor in bytes.as_chunks::<12>().0 {
            let flags = u32::from_le_bytes(descriptor[..4].try_into().expect("four bytes"));
            if flags != 0 {
                return Err(Error::NotImplemented(
                    "send filters or flags are not implemented",
                ));
            }
            let destination = u64::from_le_bytes(descriptor[4..].try_into().expect("eight bytes"));
            destinations.push(
                self.any_voice_of(destination)
                    .ok_or(Error::InvalidCall("invalid send destination"))?,
            );
        }
        Ok(Some(destinations))
    }

    /// Allocates a guest object with its vtable.
    ///
    /// The object pointer the guest holds points at the first word of the
    /// allocation, and that word holds the address of the vtable, which
    /// follows it in the same allocation. The guest never sees the vtable
    /// as a separate object.
    pub(crate) fn allocate(&mut self, memory: &mut GuestMemory, vtable: &[u64]) -> Option<u64> {
        let heap = match self.heap.filter(|heap| memory.has_heap(*heap)) {
            Some(heap) => heap,
            None => {
                let heap = memory.create_private_heap(0)?;
                self.heap = Some(heap);
                heap
            }
        };
        let size = 8 + vtable.len() * 8;
        let address = memory.map_heap_allocation(heap, size).ok()?;
        let mut data = vec![0u8; size];
        data[..8].copy_from_slice(&(address + 8).to_le_bytes());
        for (index, entry) in vtable.iter().enumerate() {
            let at = 8 + index * 8;
            data[at..at + 8].copy_from_slice(&entry.to_le_bytes());
        }
        if memory.write_bytes(address, &data).is_err() {
            memory.release_heap_allocation(heap, address);
            return None;
        }
        Some(address)
    }

    /// Frees the guest objects of one engine.
    ///
    /// Also purges the in-flight callback bookkeeping of the freed engine
    /// and voices. Live callbacks already block engine release, so this
    /// only retires stale entries; without it they leak across engine
    /// generations and keep reporting a dead voice/engine as in flight.
    pub(crate) fn free_objects(&mut self, memory: &mut GuestMemory, engine: EngineId) {
        self.engine_callbacks.remove(&engine);
        self.callback_engines.remove(&engine);
        let addresses: Vec<u64> = self
            .objects
            .iter()
            .filter(|(_, object)| object.engine == engine)
            .map(|(address, _)| *address)
            .collect();
        for address in addresses {
            if let Some(heap) = self.heap {
                memory.release_heap_allocation(heap, address);
            }
            if let Some(object) = self.objects.remove(&address)
                && let Some(voice) = object.voice
            {
                self.source_callbacks.remove(&voice);
                self.callback_voices.remove(&voice);
            }
        }
    }

    /// Frees one guest object.
    pub(crate) fn free(&mut self, memory: &mut GuestMemory, address: u64) {
        // Retire the object's callback registration with its allocation, so
        // a heap slot reused for a later object cannot inherit a stale
        // callback or a stale in-flight marking from this one.
        let voice = self.objects.get(&address).and_then(|object| object.voice);
        if let Some(voice) = voice {
            self.source_callbacks.remove(&voice);
            self.callback_voices.remove(&voice);
        }
        if let Some(heap) = self.heap {
            memory.release_heap_allocation(heap, address);
        }
    }
}

/// A guest method of one of the XAudio2 interfaces.
pub(crate) type Method =
    fn(&ServicesState, &mut GuestMemory, &Win64Args, &CpuState) -> Result<u64, ExitReason>;

/// Reads a fixed size structure from the guest.
pub(crate) fn read_struct<const N: usize>(memory: &GuestMemory, address: u64) -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    memory.read_bytes(address, &mut bytes).ok()?;
    Some(bytes)
}

/// Reads an interface identifier from the guest.
pub(crate) fn read_guid(memory: &GuestMemory, address: u64) -> Option<[u8; 16]> {
    read_struct::<16>(memory, address)
}

/// Writes a guest pointer, and reports whether the guest could read it.
pub(crate) fn write_pointer(memory: &mut GuestMemory, address: u64, value: u64) -> bool {
    memory.write_u64(address, value).is_ok()
}

/// Registers the XAudio2 services and exposes their guest addresses.
pub(crate) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let engine = expose(
        registry,
        state,
        &crate::services::xaudio2_engine::ENGINE_METHODS,
    );
    let voice = expose(
        registry,
        state,
        &crate::services::xaudio2_voice::VOICE_METHODS,
    );
    let source = crate::services::xaudio2_source::register_source(registry, state);
    let mastering = expose(
        registry,
        state,
        &crate::services::xaudio2_source::MASTERING_METHODS,
    );
    let mut xaudio2 = state.xaudio2();
    xaudio2.engine_vtable = engine.try_into().expect("the IXAudio2 vtable");
    xaudio2.voice_vtable = voice.clone().try_into().expect("the voice vtable");
    let mut source_vtable = voice.clone();
    source_vtable.extend(source);
    xaudio2.source_vtable = source_vtable.try_into().expect("the source voice vtable");
    let mut mastering_vtable = voice.clone();
    mastering_vtable.extend(mastering);
    xaudio2.mastering_vtable = mastering_vtable.try_into().expect("the mastering vtable");
}

/// Registers the methods and returns the guest address of each of them.
fn expose(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    methods: &[(&str, Method)],
) -> Vec<u64> {
    let mut table = Vec::with_capacity(methods.len());
    for (name, method) in methods {
        let method = *method;
        let owned = Arc::clone(state);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| method(&owned, memory, args, cpu),
        );
        let index = registry
            .service_index(MODULE, name)
            .expect("the XAudio2 method");
        table.push(registry.dynamic_trampolines().expose(index));
    }
    table
}

/// Whether sampled `[xaudio2]` tracing is enabled (`XENORA_XAUDIO2_LOG=1`,
/// latched per process). High-frequency paths (buffer submits, voice
/// start/stop, `GetState` polls, mixer quanta) log only through
/// [`xaudio2_sampled_log`] so a guest trace cannot flood the run log;
/// creation refusals and periodic summaries are the intended signal.
pub(crate) fn xaudio2_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("XENORA_XAUDIO2_LOG").as_deref() == Ok("1"))
}

/// Sampled-log predicate for one trace site: the first 16 events, then
/// every 512th. `counter` is a per-site static bumped only when logging
/// is enabled, so disabled sites cost one latched load and no atomic.
pub(crate) fn xaudio2_sampled_log(counter: &std::sync::atomic::AtomicU64) -> bool {
    if !xaudio2_log_enabled() {
        return false;
    }
    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    n < 16 || n % 512 == 0
}

/// Reports a guest memory failure as a host fault.
pub(crate) fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// Counts one refused creation under the counter its HRESULT names, so a
/// refused voice creation during a guest sound-system open is visible in
/// `xaudio2_call_diagnostics` and never a silent success. Errors with no
/// dedicated counter (`E_OUTOFMEMORY`, device invalidated) are counted by
/// the caller's entry counter only.
pub(crate) fn note_create_refusal(diagnostics: &mut Diagnostics, error: xenora_xaudio2::Error) {
    use xenora_xaudio2::Error;
    match error {
        Error::NotImplemented(_) => diagnostics.not_implemented += 1,
        Error::Pointer(_) => diagnostics.pointer += 1,
        Error::InvalidCall(_) => diagnostics.invalid_call += 1,
        Error::InvalidArg(_) => diagnostics.invalid_arg += 1,
        Error::OutOfMemory(_) | Error::DeviceInvalidated(_) => {}
    }
}

/// Creates the engine a guest asked for and hands the guest its pointer.
pub(crate) fn create_engine(
    state: &ServicesState,
    memory: &mut GuestMemory,
    out: u64,
    flags: u32,
    processor: u32,
    version: u32,
) -> u64 {
    let mut xaudio2 = state.xaudio2();
    xaudio2.diagnostics.creates += 1;
    let create_no = xaudio2.diagnostics.creates;
    // Capped entry trace (the first 16 creations): a guest sound-system
    // open reaches this entry only through a bound `xaudio2_9.dll` import
    // (named, or ordinal 1 from the real Bink DLL), and the trace is the
    // run-log discriminator between "never reached" and "reached and
    // refused". Every entry is counted above regardless of the cap.
    // With `XENORA_XAUDIO2_LOG=1` the periodic 512th entry is traced too.
    let traced = create_no <= 16 || (xaudio2_log_enabled() && create_no % 512 == 0);
    if traced {
        eprintln!(
            "[xaudio2] XAudio2Create entry #{create_no} ppv={out:#x} flags={flags:#x} \
             processor={processor:#x} version={version:#x}"
        );
    }
    if out == 0 {
        return E_POINTER as u64;
    }
    if !write_pointer(memory, out, 0) {
        xaudio2.diagnostics.pointer += 1;
        return E_POINTER as u64;
    }
    let engine = match xaudio2.runtime.create_engine(flags, processor) {
        Ok(engine) => engine,
        Err(error) => {
            note_create_refusal(&mut xaudio2.diagnostics, error);
            if traced {
                eprintln!(
                    "[xaudio2] XAudio2Create entry #{create_no} refused result={:#x} ({error})",
                    error.hresult()
                );
            }
            return error.hresult() as u64;
        }
    };
    let vtable = xaudio2.engine_vtable;
    let Some(address) = xaudio2.allocate(memory, &vtable) else {
        let _ = xaudio2.runtime.release_engine(engine);
        return xenora_xaudio2::hresult::E_OUTOFMEMORY as u64;
    };
    xaudio2.objects.insert(
        address,
        Object {
            kind: Kind::Engine,
            engine,
            voice: None,
            references: 1,
            destroyed: false,
            version,
        },
    );
    if !write_pointer(memory, out, address) {
        xaudio2.objects.remove(&address);
        if let Some(heap) = xaudio2.heap {
            memory.release_heap_allocation(heap, address);
        }
        let _ = xaudio2.runtime.release_engine(engine);
        xaudio2.diagnostics.pointer += 1;
        return E_POINTER as u64;
    }
    if traced {
        eprintln!("[xaudio2] XAudio2Create entry #{create_no} created engine={address:#x}");
    }
    S_OK as u64
}

#[cfg(test)]
mod callback_guard_tests {
    use super::*;

    const ENGINE_ADDR: u64 = 0x1000;
    const VOICE_ADDR: u64 = 0x2000;
    const TEB: u64 = 0xB000;

    /// A live engine with a mastering voice registered as guest objects.
    fn setup() -> (XAudio2, EngineId, VoiceId) {
        let mut xaudio2 = XAudio2::default();
        let engine = xaudio2.runtime.create_engine(0, 1).unwrap();
        let voice = xaudio2
            .runtime
            .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 0)
            .unwrap();
        xaudio2.objects.insert(
            ENGINE_ADDR,
            Object {
                kind: Kind::Engine,
                engine,
                voice: None,
                references: 1,
                destroyed: false,
                version: 0,
            },
        );
        xaudio2.objects.insert(
            VOICE_ADDR,
            Object {
                kind: Kind::Mastering,
                engine,
                voice: Some(voice),
                references: 1,
                destroyed: false,
                version: 0,
            },
        );
        (xaudio2, engine, voice)
    }

    #[test]
    fn unbalanced_callback_leaves_do_not_stick_or_underflow() {
        let (mut xaudio2, engine, voice) = setup();
        // Leaves with no matching enter are no-ops, not underflows.
        xaudio2.leave_callback(TEB, voice);
        xaudio2.leave_engine_callback(TEB, engine);
        assert!(!xaudio2.voice_callback_in_flight(voice));
        assert!(!xaudio2.engine_callback_in_flight(engine));
        assert!(!xaudio2.callback_from_thread(TEB));
        // A balanced pair still registers and then clears in-flight state,
        // and a repeated leave afterwards cannot resurrect it.
        xaudio2.enter_callback(TEB, voice);
        xaudio2.enter_engine_callback(TEB, engine);
        assert!(xaudio2.voice_callback_in_flight(voice));
        assert!(xaudio2.engine_callback_in_flight(engine));
        xaudio2.leave_callback(TEB, voice);
        xaudio2.leave_engine_callback(TEB, engine);
        xaudio2.leave_callback(TEB, voice);
        assert!(!xaudio2.voice_callback_in_flight(voice));
        assert!(!xaudio2.engine_callback_in_flight(engine));
        assert!(!xaudio2.callback_from_thread(TEB));
    }

    #[test]
    fn free_objects_purges_in_flight_callback_entries() {
        let (mut xaudio2, engine, voice) = setup();
        xaudio2.enter_callback(TEB, voice);
        xaudio2.enter_engine_callback(TEB, engine);
        xaudio2.source_callbacks.insert(voice, 0x9000);
        xaudio2.engine_callbacks.insert(engine, 0x8000);
        let mut memory = GuestMemory::new();
        xaudio2.free_objects(&mut memory, engine);
        assert!(!xaudio2.voice_callback_in_flight(voice));
        assert!(!xaudio2.engine_callback_in_flight(engine));
        assert!(!xaudio2.source_callbacks.contains_key(&voice));
        assert!(!xaudio2.engine_callbacks.contains_key(&engine));
        assert!(!xaudio2.objects.contains_key(&ENGINE_ADDR));
        assert!(!xaudio2.objects.contains_key(&VOICE_ADDR));
        // A callback task dropped after teardown leaves late, safely.
        xaudio2.leave_callback(TEB, voice);
        xaudio2.leave_engine_callback(TEB, engine);
        assert!(!xaudio2.callback_from_thread(TEB));
    }
}

#[cfg(test)]
mod create_trace_tests {
    use super::*;
    use crate::memory::MemoryPermissions;
    use std::sync::Arc;

    const OUT: u64 = 0x5000;

    #[test]
    fn create_entries_are_counted_and_refusals_name_their_counter() {
        let state = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut memory = GuestMemory::new();
        memory
            .map_region(OUT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();

        // A nonzero engine flag is an honest E_NOTIMPL refusal: the out
        // pointer is nulled, the entry is counted, and the refusal lands
        // under its named counter instead of passing silently.
        memory.write_u64(OUT, 0xAAAA).unwrap();
        assert_eq!(
            create_engine(&state, &mut memory, OUT, 1, 1, 0),
            xenora_xaudio2::hresult::E_NOTIMPL as u64
        );
        assert_eq!(memory.read_u64(OUT).unwrap(), 0);
        // A null out pointer is counted as an entry too.
        assert_eq!(
            create_engine(&state, &mut memory, 0, 0, 1, 0),
            E_POINTER as u64
        );
        // A well-formed creation succeeds and writes a live engine.
        assert_eq!(
            create_engine(&state, &mut memory, OUT, 0, 1, 0),
            S_OK as u64
        );
        assert_ne!(memory.read_u64(OUT).unwrap(), 0);

        let diagnostics = state.xaudio2_call_diagnostics();
        assert_eq!(diagnostics.creates, 3);
        assert_eq!(diagnostics.not_implemented, 1);
        assert_eq!(diagnostics.pointer, 0);
    }

    #[test]
    fn create_with_the_xbox_no_shape_flag_succeeds() {
        // The movie-sound DLL this boundary was traced for opens its
        // engine as XAudio2Create(out, 0x0400, 1): the Xbox-only
        // XAUDIO2_DO_NOT_USE_SHAPE bit. It must create the engine, not
        // refuse the whole sound-system open.
        let state = Arc::new(ServicesState::new(Arc::new(
            crate::services::MockClock::new(0),
        )));
        let mut memory = GuestMemory::new();
        memory
            .map_region(OUT, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_engine(&state, &mut memory, OUT, 0x0400, 1, 0),
            S_OK as u64
        );
        assert_ne!(memory.read_u64(OUT).unwrap(), 0);
        let diagnostics = state.xaudio2_call_diagnostics();
        assert_eq!(diagnostics.creates, 1);
        assert_eq!(diagnostics.not_implemented, 0);
    }
}
