// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal AudioToolbox bindings for the default macOS output audio unit.
//! ABI declarations are derived from the public Apple SDK AudioToolbox and
//! CoreAudioTypes headers. No input device or third-party runtime is involved.

use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    AudioConsumer, AudioDiagnostics, AudioError, AudioProducer, AudioRing, CHANNELS,
    DEFAULT_CAPACITY_FRAMES, SAMPLE_RATE, audio_trace_enabled, xaudio2_log_enabled,
};

type AudioComponent = *mut c_void;
type AudioUnit = *mut c_void;

#[repr(C)]
struct ComponentDescription {
    component_type: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct StreamDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    first: AudioBuffer,
}

type RenderCallback = unsafe extern "C" fn(
    *mut c_void,
    *mut u32,
    *const c_void, // AudioTimeStamp (unused)
    u32,
    u32,
    *mut AudioBufferList,
) -> i32;

#[repr(C)]
struct CallbackDescription {
    callback: RenderCallback,
    context: *mut c_void,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        previous: AudioComponent,
        description: *const ComponentDescription,
    ) -> AudioComponent;
    fn AudioComponentInstanceNew(component: AudioComponent, unit: *mut AudioUnit) -> i32;
    fn AudioComponentInstanceDispose(unit: AudioUnit) -> i32;
    fn AudioUnitSetProperty(
        unit: AudioUnit,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        bytes: u32,
    ) -> i32;
    fn AudioUnitGetProperty(
        unit: AudioUnit,
        property: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        bytes: *mut u32,
    ) -> i32;
    fn AudioUnitInitialize(unit: AudioUnit) -> i32;
    fn AudioUnitUninitialize(unit: AudioUnit) -> i32;
    fn AudioOutputUnitStart(unit: AudioUnit) -> i32;
    fn AudioOutputUnitStop(unit: AudioUnit) -> i32;
}

const INPUT_SCOPE: u32 = 1;
const STREAM_FORMAT: u32 = 8;
const SET_RENDER_CALLBACK: u32 = 23;
const OUTPUT_IS_SILENCE: u32 = 1 << 4;
/// `kAudioUnitErr_InvalidParameter` (`AUComponent.h`): returned from the
/// render callback for a buffer list this file cannot fill safely.
const PARAM_ERROR: i32 = -10878;
/// `kAudioUnitErr_FormatNotSupported` (`AUComponent.h`): reported when the
/// unit negotiates a stream format other than the requested one.
const FORMAT_NOT_SUPPORTED: i32 = -10868;
/// `kAudioFormatFlagIsFloat` (`CoreAudioBaseTypes.h`).
const FORMAT_FLAG_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsBigEndian`. Clear means little-endian, which is the
/// native byte order on Apple Silicon (ARM64).
const FORMAT_FLAG_BIG_ENDIAN: u32 = 1 << 1;
/// `kAudioFormatFlagIsPacked`.
const FORMAT_FLAG_PACKED: u32 = 1 << 3;
/// `kAudioFormatFlagIsNonInterleaved`. The render callback fills one
/// interleaved buffer, so a negotiated format with this bit set is refused
/// at open time instead of failing (or garbling) every callback.
const FORMAT_FLAG_NON_INTERLEAVED: u32 = 1 << 5;
// The guest scheduler must not wait indefinitely for a failed native device.
// Initial device negotiation can be noticeably slower than a running device.
const DRIVER_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const DRIVER_CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

fn status(operation: &'static str, result: i32) -> Result<(), AudioError> {
    if result == 0 {
        Ok(())
    } else {
        Err(AudioError::Native {
            operation,
            status: result,
        })
    }
}

/// The one stream format this output requests and its render callback
/// fills: 48 kHz interleaved stereo IEEE float32. Flags are float|packed
/// with the big-endian bit clear, i.e. little-endian on Apple Silicon
/// (`kAudioFormatFlagsNativeFloatPacked`, `CoreAudioBaseTypes.h`).
fn requested_format() -> StreamDescription {
    let bytes_per_frame = (CHANNELS * std::mem::size_of::<f32>()) as u32;
    StreamDescription {
        sample_rate: f64::from(SAMPLE_RATE),
        format_id: u32::from_be_bytes(*b"lpcm"),
        format_flags: FORMAT_FLAG_FLOAT | FORMAT_FLAG_PACKED,
        bytes_per_packet: bytes_per_frame,
        frames_per_packet: 1,
        bytes_per_frame,
        channels_per_frame: CHANNELS as u32,
        bits_per_channel: (std::mem::size_of::<f32>() * 8) as u32,
        reserved: 0,
    }
}

/// Whether a negotiated format has exactly the data layout the render
/// callback writes. The packed bit is not required explicitly: the SDK
/// documents it as implied when `(mBitsPerChannel / 8) *
/// mChannelsPerFrame == mBytesPerFrame` (`CoreAudioBaseTypes.h`), which
/// the byte checks below already pin. Rate, channel count and layout must
/// match exactly; anything else would be played at the wrong speed or
/// with garbled channels, so opening fails instead.
fn negotiated_format_is_usable(format: &StreamDescription) -> bool {
    let bytes_per_frame = (CHANNELS * std::mem::size_of::<f32>()) as u32;
    format.sample_rate == f64::from(SAMPLE_RATE)
        && format.format_id == u32::from_be_bytes(*b"lpcm")
        && format.channels_per_frame == CHANNELS as u32
        && format.bits_per_channel == (std::mem::size_of::<f32>() * 8) as u32
        && format.frames_per_packet == 1
        && format.bytes_per_frame == bytes_per_frame
        && format.bytes_per_packet == bytes_per_frame
        && format.format_flags & FORMAT_FLAG_FLOAT != 0
        && format.format_flags & FORMAT_FLAG_BIG_ENDIAN == 0
        && format.format_flags & FORMAT_FLAG_NON_INTERLEAVED == 0
}

// ---------------------------------------------------------------------------
// Measurement (additive instrumentation only; no behavior change).
//
// Basis in the macOS SDK headers:
// - `<mach/mach_time.h>`: `mach_absolute_time()` returns a monotonic tick
//   count; `mach_timebase_info()` gives (numer, denom) converting ticks to
//   nanoseconds as ticks * numer / denom. This is the clock Core Audio
//   timestamps (`AudioTimeStamp`) are expressed in, so callback durations
//   measured with it are directly comparable to the buffer deadline: a
//   callback must finish before the device needs the next buffer, i.e.
//   within frames / 48 kHz (about 10.7 ms for 512 frames). The histogram's
//   10 ms overflow bound is that typical period.
// - `<os/signpost.h>`: `os_signpost_interval_begin`/`_end` emit an interval
//   under a generated id; with an `os_log_create` handle in category
//   `DynamicTracing`, `os_signpost_enabled()` is true only while a
//   performance tool such as Instruments records. The emit entry point and
//   the no-argument 2-byte buffer form are copied from the SDK macro
//   expansion, matching the established pattern in `crates/metal`.
// - `<sys/qos.h>`: "Threads created by pthread_create() without an
//   attribute specifying a QOS class will default to QOS_CLASS_DEFAULT."
//
// Overhead when measurement is off (the default): `audio_trace_enabled()`
// is a latched `OnceLock` load. The render callback then takes no
// `mach_absolute_time()` sample, performs no signpost FFI (not even
// `os_signpost_enabled` or log creation) and formats no log line; the only
// always-on addition is the starved-render counter increment in
// `AudioConsumer::render`, taken only on the underrun branch. When on,
// timing is two `mach_absolute_time()` calls plus one relaxed bucket
// increment per callback, and an xrun line is formatted on the (already
// failing) starved-render path only.

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[used]
static SIGNPOST_DSO: u8 = 0;

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    fn _os_log_create(
        dso: *mut c_void,
        subsystem: *const std::ffi::c_char,
        category: *const std::ffi::c_char,
    ) -> *mut c_void;
    fn os_signpost_enabled(log: *mut c_void) -> bool;
    fn os_signpost_id_generate(log: *mut c_void) -> u64;
    fn _os_signpost_emit_with_name_impl(
        dso: *mut c_void,
        log: *mut c_void,
        signpost_type: u8,
        signpost_id: u64,
        name: *const std::ffi::c_char,
        format: *const std::ffi::c_char,
        buf: *mut u8,
        size: u32,
    );
}

const SIGNPOST_INTERVAL_BEGIN: u8 = 1;
const SIGNPOST_INTERVAL_END: u8 = 2;

/// Monotonic nanoseconds from `mach_absolute_time()`. The timebase is
/// queried once per process; on the (never observed) query failure the
/// ratio falls back to 1/1 ticks, which keeps durations monotonic even if
/// their scale would be wrong. Only called while measurement is enabled.
fn mach_now_ns() -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `info` is writable storage for the returned timebase.
        let result = unsafe { mach_timebase_info(&mut info) };
        if result == 0 && info.denom != 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    });
    // SAFETY: `mach_absolute_time` takes no arguments and is callable from
    // the real-time callback; it advances monotonically.
    let ticks = unsafe { mach_absolute_time() };
    let ns = u128::from(ticks) * u128::from(numer) / u128::from(denom);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

fn signpost_log() -> *mut c_void {
    // Stored as an address: raw pointers are neither `Send` nor `Sync` for
    // the `OnceLock`, while `os_log_t` handles are thread-safe and this one
    // is process-lifetime (intentionally never released).
    static LOG: OnceLock<usize> = OnceLock::new();
    *LOG.get_or_init(|| unsafe {
        _os_log_create(
            ptr::from_ref(&SIGNPOST_DSO).cast_mut().cast(),
            c"org.xenora.app".as_ptr(),
            c"DynamicTracing".as_ptr(),
        ) as usize
    }) as *mut c_void
}

fn signpost_emit(signpost_type: u8, signpost_id: u64, name: &'static CStr) {
    // SAFETY: `signpost_log` is process-lifetime and callers check it for
    // null before generating an id; `name` is a `&'static CStr`; the empty
    // format carries no arguments and the zeroed 8-byte buffer passed with
    // size 2 replicates the SDK macro's no-argument form (see the matching
    // note in `crates/metal/src/archive.rs`).
    let mut buf = [0u64; 1];
    unsafe {
        _os_signpost_emit_with_name_impl(
            ptr::from_ref(&SIGNPOST_DSO).cast_mut().cast(),
            signpost_log(),
            signpost_type,
            signpost_id,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast::<u8>(),
            2,
        );
    }
}

/// Latch every lazily initialized value the render callback can touch (the
/// measurement gate, the mach timebase and the signpost log) on the control
/// thread before the real-time callback runs. `OnceLock` initialization takes
/// an internal lock, and the gate's first evaluation reads the process
/// environment (guarded by the environment lock) and may allocate; doing that
/// here keeps Core Audio's real-time thread on plain atomic loads instead.
/// When measurement is off only the gate is latched, which is the one load the
/// callback always performs.
fn warm_render_path() {
    if !audio_trace_enabled() {
        return;
    }
    let _ = mach_now_ns();
    let log = signpost_log();
    if !log.is_null() {
        // SAFETY: `log` is the process-lifetime handle from `signpost_log`.
        let _ = unsafe { os_signpost_enabled(log) };
    }
}

/// One `os_signpost` interval around the render callback. `id == 0`
/// (`OS_SIGNPOST_ID_NULL`) is the inactive interval: with measurement off,
/// `begin` returns after the latched-gate load without any FFI call, and
/// `Drop` is then a no-op. With measurement on but no performance tool
/// recording, `os_signpost_enabled` is false and the interval stays
/// inactive, so the only extra cost is that one call per callback. `Drop`
/// emits END so every exit path (including `PARAM_ERROR` returns) closes
/// the interval; END does not re-check enablement.
struct AudioSignpostInterval {
    id: u64,
    name: &'static CStr,
}

impl AudioSignpostInterval {
    fn begin(name: &'static CStr) -> Self {
        if !audio_trace_enabled() {
            return Self { id: 0, name };
        }
        let log = signpost_log();
        // SAFETY: `log` is the process-lifetime handle from `signpost_log`.
        let id = unsafe {
            if log.is_null() || !os_signpost_enabled(log) {
                0
            } else {
                os_signpost_id_generate(log)
            }
        };
        if id != 0 {
            signpost_emit(SIGNPOST_INTERVAL_BEGIN, id, name);
        }
        Self { id, name }
    }
}

impl Drop for AudioSignpostInterval {
    fn drop(&mut self) {
        if self.id != 0 {
            signpost_emit(SIGNPOST_INTERVAL_END, self.id, self.name);
        }
    }
}

/// Native 48 kHz stereo output with the Audio Unit owned by a dedicated driver
/// thread. The producer handle is movable between threads, and the real-time
/// callback only accesses the preallocated ring.
pub struct RealtimeAudio {
    producer: AudioProducer,
    commands: Option<Sender<DriverCommand>>,
    driver: Option<JoinHandle<()>>,
    finished: Receiver<Result<(), AudioError>>,
}

/// Native audio output handle.
pub type AudioOutput = RealtimeAudio;

enum DriverCommand {
    SetRunning {
        running: bool,
        result: SyncSender<Result<(), AudioError>>,
    },
    DrainAndStop,
}

impl RealtimeAudio {
    /// Open and start native audio on a dedicated thread, returning only after
    /// the device has initialized successfully.
    pub fn try_open() -> Result<Self, AudioError> {
        let mut output = Self::try_open_paused()?;
        output.start()?;
        Ok(output)
    }

    /// Open and initialize the output unit without starting it, allowing the
    /// producer to queue initial frames before the real-time callback begins.
    pub fn try_open_paused() -> Result<Self, AudioError> {
        let (producer, consumer) = AudioRing::new(DEFAULT_CAPACITY_FRAMES)?.split();
        let (commands, receiver) = mpsc::channel::<DriverCommand>();
        let (ready, started) = mpsc::sync_channel(1);
        let (complete, finished) = mpsc::sync_channel(1);
        // QoS audit: this is the control thread (it blocks on `receiver`
        // and issues Audio Unit start/stop); the real-time render callback
        // runs on Core Audio's own HAL thread, not this one. No QoS class
        // is set here, deliberately: Rust's `thread::Builder` offers no QoS
        // attribute, so the thread is a plain `pthread_create` and, per
        // SDK `<sys/qos.h>`, defaults to `QOS_CLASS_DEFAULT` (0x15) — inside
        // the intended DEFAULT/UTILITY band. Do not "optimize" this to
        // USER_INTERACTIVE: a mostly-blocked control thread must not sit
        // above the work it merely starts and stops.
        let driver = thread::Builder::new()
            .name("xenora-audio".into())
            .spawn(move || {
                let result = run_driver(consumer, receiver, ready);
                let _ = complete.send(result);
            })
            .map_err(|_| AudioError::DriverStopped)?;
        match wait_for_driver(&started, DRIVER_OPEN_TIMEOUT) {
            Ok(()) => Ok(Self {
                producer,
                commands: Some(commands),
                driver: Some(driver),
                finished,
            }),
            Err(error) => {
                // If initialization is still inside CoreAudio, dropping the
                // channel requests disposal as soon as that operation returns.
                // The owner thread retains all callback state in the meantime.
                drop(commands);
                drop(driver);
                Err(error)
            }
        }
    }

    fn set_running(&mut self, running: bool) -> Result<(), AudioError> {
        let (send, receive) = mpsc::sync_channel(1);
        let commands = self.commands.as_ref().ok_or(AudioError::DriverStopped)?;
        if commands
            .send(DriverCommand::SetRunning {
                running,
                result: send,
            })
            .is_err()
        {
            self.commands.take();
            return Err(AudioError::DriverStopped);
        }
        let result = wait_for_driver(&receive, DRIVER_CONTROL_TIMEOUT);
        if matches!(
            result,
            Err(AudioError::DriverTimeout | AudioError::DriverStopped)
        ) {
            // Do not send additional commands behind a stalled operation.
            self.commands.take();
        }
        result
    }

    /// Restart playback if stopped. Queued frames are preserved.
    pub fn start(&mut self) -> Result<(), AudioError> {
        self.set_running(true)
    }

    /// Stop playback. The queue remains available to the producer.
    pub fn stop(&mut self) -> Result<(), AudioError> {
        self.set_running(false)
    }

    /// Submit complete stereo frames, returning the accepted frame count.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        if self.commands.is_none() || self.is_finished() {
            return Err(AudioError::DriverStopped);
        }
        self.producer.push_interleaved(samples)
    }

    /// Close submission and asynchronously drain queued audio on the device
    /// owner thread. The owner stops and disposes the output after a bounded
    /// drain, even if the caller never polls it again. Use `close` to collect
    /// the driver's final result once `is_finished` returns true.
    pub fn finish(&mut self) -> Result<(), AudioError> {
        self.commands
            .take()
            .ok_or(AudioError::DriverStopped)?
            .send(DriverCommand::DrainAndStop)
            .map_err(|_| AudioError::DriverStopped)
    }

    /// Whether the native owner has exited and can be joined without waiting
    /// for a device operation.
    pub fn is_finished(&self) -> bool {
        self.driver.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Count queued frames.
    pub fn queued_frames(&self) -> usize {
        self.producer.queued_frames()
    }

    /// Count available queue frames.
    pub fn free_frames(&self) -> usize {
        self.producer.free_frames()
    }

    /// Snapshot playback counters across the producer and audio thread.
    pub fn diagnostics(&self) -> AudioDiagnostics {
        self.producer.diagnostics()
    }

    /// Shut down the native driver and join its thread. Reports a stop,
    /// driver error or timeout. After a timeout, the owner thread retains the
    /// unit and disposes it when CoreAudio returns.
    pub fn close(mut self) -> Result<(), AudioError> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> Result<(), AudioError> {
        self.commands.take();
        let Some(driver) = self.driver.take() else {
            return Ok(());
        };
        let result = wait_for_driver(&self.finished, DRIVER_CONTROL_TIMEOUT);
        if result == Err(AudioError::DriverTimeout) {
            // There is no portable safe way to cancel an Audio Unit call. A
            // detached owner retains the callback context until it can stop.
            return result;
        }
        driver.join().map_err(|_| AudioError::DriverStopped)?;
        result
    }
}

impl Drop for RealtimeAudio {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn wait_for_driver(
    receiver: &Receiver<Result<(), AudioError>>,
    timeout: Duration,
) -> Result<(), AudioError> {
    receiver
        .recv_timeout(timeout)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => AudioError::DriverTimeout,
            RecvTimeoutError::Disconnected => AudioError::DriverStopped,
        })?
}

fn run_driver(
    consumer: AudioConsumer,
    receiver: Receiver<DriverCommand>,
    ready: SyncSender<Result<(), AudioError>>,
) -> Result<(), AudioError> {
    let mut device = match NativeDevice::open(consumer) {
        Ok(device) => {
            let _ = ready.send(Ok(()));
            device
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return Err(error);
        }
    };
    while let Ok(command) = receiver.recv() {
        match command {
            DriverCommand::SetRunning { running, result } => {
                let operation = if running {
                    device.start()
                } else {
                    device.stop()
                };
                let _ = result.send(operation);
            }
            DriverCommand::DrainAndStop => {
                let drained = device.drain();
                let closed = device.shutdown();
                return drained.and(closed);
            }
        }
    }
    device.shutdown()
}

struct NativeDevice {
    unit: AudioUnit,
    consumer: *mut AudioConsumer,
    initialized: bool,
    running: bool,
}

impl NativeDevice {
    fn open(consumer: AudioConsumer) -> Result<Self, AudioError> {
        let description = ComponentDescription {
            component_type: u32::from_be_bytes(*b"auou"),
            subtype: u32::from_be_bytes(*b"def "),
            manufacturer: u32::from_be_bytes(*b"appl"),
            flags: 0,
            flags_mask: 0,
        };
        // SAFETY: the SDK declaration matches the repr(C) description and
        // accepts a null previous-component handle for the initial search.
        let component = unsafe { AudioComponentFindNext(ptr::null_mut(), &description) };
        if component.is_null() {
            return Err(AudioError::DeviceUnavailable);
        }
        let mut unit = ptr::null_mut();
        // SAFETY: component is the handle returned by the preceding API, and
        // unit is writable storage for the returned opaque instance.
        if let Err(error) = status("AudioComponentInstanceNew", unsafe {
            AudioComponentInstanceNew(component, &mut unit)
        }) {
            // A failed creation can still have produced an instance handle;
            // dispose it rather than leaking it. A null handle (the usual
            // failure shape) has nothing to dispose.
            if !unit.is_null() {
                // SAFETY: `unit` was written by the preceding API call.
                let _ = unsafe { AudioComponentInstanceDispose(unit) };
            }
            return Err(error);
        }
        if unit.is_null() {
            return Err(AudioError::DeviceUnavailable);
        }
        let output = Self {
            unit,
            consumer: Box::into_raw(Box::new(consumer)),
            initialized: false,
            running: false,
        };
        output.configure()
    }

    fn configure(mut self) -> Result<Self, AudioError> {
        let format = requested_format();
        self.input_property(STREAM_FORMAT, &format)?;
        self.input_property(
            SET_RENDER_CALLBACK,
            &CallbackDescription {
                callback: render,
                context: self.consumer.cast(),
            },
        )?;
        // SAFETY: the instance is uniquely owned and has been configured.
        status("AudioUnitInitialize", unsafe {
            AudioUnitInitialize(self.unit)
        })?;
        self.initialized = true;
        // `AudioUnitSetProperty` succeeding does not prove the unit kept
        // the requested format: `kAudioUnitProperty_StreamFormat` is a
        // read/write property (`AudioUnitProperties.h`), and negotiation
        // is only final once the unit is initialized (AUHAL, for example,
        // finalizes its frame-slice size at initialization). Read the
        // negotiated format back and refuse anything whose layout is not
        // the interleaved stereo float32 the render callback fills;
        // playing ring frames through a different rate or layout would
        // change pitch/speed or garble channels. `self` is dropped on
        // this error path, and `initialized` above makes shutdown
        // uninitialize before disposing.
        let mut negotiated = StreamDescription {
            sample_rate: 0.0,
            format_id: 0,
            format_flags: 0,
            bytes_per_packet: 0,
            frames_per_packet: 0,
            bytes_per_frame: 0,
            channels_per_frame: 0,
            bits_per_channel: 0,
            reserved: 0,
        };
        self.input_property_get(STREAM_FORMAT, &mut negotiated)?;
        if !negotiated_format_is_usable(&negotiated) {
            // The refusal otherwise surfaces only as a generic open
            // failure far from this site; name the negotiated layout so
            // a device that cannot do 48 kHz stereo float32 is
            // distinguishable from a missing device in the run log.
            if xaudio2_log_enabled() {
                eprintln!(
                    "[xaudio2] audio output negotiated format refused rate={} channels={} \
                     format_id={:#x} flags={:#x} bits={} bytes_per_frame={}",
                    negotiated.sample_rate,
                    negotiated.channels_per_frame,
                    negotiated.format_id,
                    negotiated.format_flags,
                    negotiated.bits_per_channel,
                    negotiated.bytes_per_frame,
                );
            }
            return Err(AudioError::Native {
                operation: "negotiated StreamFormat",
                status: FORMAT_NOT_SUPPORTED,
            });
        }
        Ok(self)
    }

    fn input_property_get<T>(&self, property: u32, value: &mut T) -> Result<(), AudioError> {
        let mut bytes = std::mem::size_of::<T>() as u32;
        // SAFETY: callers use the SDK's documented repr(C) property types.
        // AudioUnitGetProperty writes at most `bytes` bytes into `value`
        // and reports the size it used; a short or long report does not
        // describe the type the caller asked for and is refused.
        status("AudioUnitGetProperty", unsafe {
            AudioUnitGetProperty(
                self.unit,
                property,
                INPUT_SCOPE,
                0,
                ptr::from_mut(value).cast(),
                &mut bytes,
            )
        })?;
        if bytes != std::mem::size_of::<T>() as u32 {
            return Err(AudioError::Native {
                operation: "AudioUnitGetProperty",
                status: FORMAT_NOT_SUPPORTED,
            });
        }
        Ok(())
    }

    fn input_property<T>(&self, property: u32, value: &T) -> Result<(), AudioError> {
        // SAFETY: callers use the two SDK's documented repr(C) property
        // types. AudioUnitSetProperty copies the supplied property data.
        status("AudioUnitSetProperty", unsafe {
            AudioUnitSetProperty(
                self.unit,
                property,
                INPUT_SCOPE,
                0,
                ptr::from_ref(value).cast(),
                std::mem::size_of::<T>() as u32,
            )
        })
    }

    fn start(&mut self) -> Result<(), AudioError> {
        if !self.running {
            // Pay every one-time latch (gate, timebase, signpost log) here,
            // on this control thread, so the first real-time callback cannot
            // take a lock or allocate. See `warm_render_path`.
            warm_render_path();
            // SAFETY: a successfully initialized output unit is owned by self.
            status("AudioOutputUnitStart", unsafe {
                AudioOutputUnitStart(self.unit)
            })?;
            self.running = true;
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        if self.running {
            // SAFETY: an active output unit is owned by self.
            status("AudioOutputUnitStop", unsafe {
                AudioOutputUnitStop(self.unit)
            })?;
            self.running = false;
        }
        Ok(())
    }
}

impl NativeDevice {
    fn drain(&mut self) -> Result<(), AudioError> {
        // SAFETY: self owns the callback context until disposal. AudioConsumer
        // exposes only atomic counters here; the callback remains the sole
        // queue reader. The producer closed submission before sending Finish.
        let consumer = self.consumer;
        let queued_frames = || unsafe { (*consumer).queued_frames() };
        if queued_frames() == 0 {
            return Ok(());
        }
        self.start()?;
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while queued_frames() != 0 {
            if Instant::now() >= deadline {
                return Err(AudioError::DriverTimeout);
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), AudioError> {
        if self.unit.is_null() {
            return Ok(());
        }
        let stopped = self.stop();
        let uninitialized = if self.initialized {
            // SAFETY: the native instance is still uniquely owned.
            status("AudioUnitUninitialize", unsafe {
                AudioUnitUninitialize(self.unit)
            })
        } else {
            Ok(())
        };
        // SAFETY: self owns the unit. Disposing it removes the registered
        // callback. On failure the callback lifetime is uncertain; retain
        // its context to avoid a use-after-free.
        let disposed = status("AudioComponentInstanceDispose", unsafe {
            AudioComponentInstanceDispose(self.unit)
        });
        self.unit = ptr::null_mut();
        if disposed.is_ok() {
            // SAFETY: the pointer was obtained with Box::into_raw and no
            // native callback can continue after successful disposal.
            unsafe { drop(Box::from_raw(self.consumer)) };
        }
        stopped.and(uninitialized).and(disposed)
    }
}

impl Drop for NativeDevice {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

unsafe extern "C" fn render(
    context: *mut c_void,
    flags: *mut u32,
    _timestamp: *const c_void,
    _bus: u32,
    frames: u32,
    buffers: *mut AudioBufferList,
) -> i32 {
    // Measurement (additive; see the measurement section above): with
    // `XENORA_AUDIO_TRACE` off the guard is inactive and no timestamp is
    // taken, so this costs one latched-gate load and one branch. The guard
    // is declared first so `Drop` closes the interval on every return path.
    let _signpost = AudioSignpostInterval::begin(c"audio_render");
    let callback_start_ns = if audio_trace_enabled() {
        Some(mach_now_ns())
    } else {
        None
    };
    if context.is_null() || buffers.is_null() {
        return PARAM_ERROR;
    }
    // SAFETY: the Audio Unit supplies its current AudioBufferList. Only
    // inspect the first AudioBuffer when the list represents one buffer.
    let count = unsafe { ptr::addr_of!((*buffers).count).read() };
    if count != 1 {
        return PARAM_ERROR;
    }
    // SAFETY: count confirms that the variable-length list includes its first
    // buffer. It is exclusively borrowed during this callback.
    let buffer = unsafe { &mut *ptr::addr_of_mut!((*buffers).first) };
    let requested_frames = frames as usize;
    let samples = requested_frames * CHANNELS;
    if buffer.channels != CHANNELS as u32
        || buffer.data.is_null()
        || !(buffer.data as usize).is_multiple_of(std::mem::align_of::<f32>())
        || (buffer.bytes as usize) < samples * std::mem::size_of::<f32>()
    {
        return PARAM_ERROR;
    }
    // SAFETY: the buffer is provided exclusively to the render callback;
    // the complete sample count fits its byte size and matches the format.
    // It may be uninitialized on entry. The consumer writes every sample.
    let output =
        unsafe { std::slice::from_raw_parts_mut(buffer.data.cast::<MaybeUninit<f32>>(), samples) };
    // SAFETY: callback context is retained until successful unit disposal.
    // A shared reference suffices; the output unit has one render consumer.
    let consumer = unsafe { &*context.cast::<AudioConsumer>() };
    let copied = consumer.render(output, MaybeUninit::new);
    // Measurement only (never reached with measurement off): bucket the
    // entry-to-end-of-copy duration, and log starved callbacks as xruns.
    // The log line formats only when measurement was explicitly enabled;
    // that opt-in accepts the stdio cost on this already-starved path.
    if let Some(started_ns) = callback_start_ns {
        let duration_ns = mach_now_ns().saturating_sub(started_ns);
        consumer.record_callback_duration_ns(duration_ns);
        if copied < frames as usize {
            // Sampled: a starved device can underrun on most callbacks,
            // and one line per callback would flood the run log exactly
            // when the guest is already struggling. First 16 events,
            // then every 512th.
            let events = consumer.underrun_events();
            if events <= 16 || events % 512 == 0 {
                eprintln!(
                    "[xenora-audio] xrun underrun_events={events} requested_frames={} copied_frames={} missing_frames={} duration_ns={duration_ns}",
                    frames,
                    copied,
                    frames as usize - copied,
                );
            }
        }
    }
    if !flags.is_null() {
        // SAFETY: the callback's optional flag pointer is writable for this call.
        unsafe {
            // The silence flag is a hint that the buffer just filled holds
            // only zeroes (`AUComponent.h`), which the ring guarantees
            // when it copied nothing. A zero-frame callback fills nothing,
            // so it neither sets nor clears the flag. A partial copy is
            // real audio followed by silence, so the flag stays clear.
            if requested_frames > 0 && copied == 0 {
                *flags |= OUTPUT_IS_SILENCE;
            } else if copied > 0 {
                *flags &= !OUTPUT_IS_SILENCE;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_callback_updates_silence_flag_and_preserves_other_flags() {
        let (mut producer, mut consumer) = AudioRing::new(2).unwrap().split();
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        let mut data = [0.0f32; 2];
        let mut buffers = AudioBufferList {
            count: 1,
            first: AudioBuffer {
                channels: 2,
                bytes: 8,
                data: data.as_mut_ptr().cast(),
            },
        };
        let mut flags = 0x4;
        // SAFETY: the context, flags and list are valid for these synchronous
        // callback invocations, and the buffer has one interleaved stereo frame.
        unsafe {
            assert_eq!(
                render(context, &mut flags, ptr::null(), 0, 1, &mut buffers),
                0
            );
            assert_eq!(flags, 0x4 | OUTPUT_IS_SILENCE);
            assert_eq!(data, [0.0, 0.0]);
            assert_eq!(producer.push_interleaved(&[0.25, -0.5]), Ok(1));
            assert_eq!(
                render(context, &mut flags, ptr::null(), 0, 1, &mut buffers),
                0
            );
            assert_eq!(flags, 0x4);
            assert_eq!(data, [0.25, -0.5]);
        }
    }

    #[test]
    fn render_callback_initializes_every_sample_including_underrun() {
        let (mut producer, mut consumer) = AudioRing::new(2).unwrap().split();
        producer.push_interleaved(&[0.25, -0.5]).unwrap();
        let mut data = [MaybeUninit::<f32>::uninit(); 6];
        let mut buffers = AudioBufferList {
            count: 1,
            first: AudioBuffer {
                channels: 2,
                bytes: 24,
                data: data.as_mut_ptr().cast(),
            },
        };
        // SAFETY: the callback receives six writable sample slots and a live
        // context. It initializes all requested slots before returning success.
        let actual = unsafe {
            assert_eq!(
                render(
                    ptr::from_mut(&mut consumer).cast(),
                    ptr::null_mut(),
                    ptr::null(),
                    0,
                    3,
                    &mut buffers
                ),
                0
            );
            data.map(|sample| sample.assume_init())
        };
        assert_eq!(actual, [0.25, -0.5, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(producer.diagnostics().underrun_frames, 2);
    }

    #[test]
    fn a_stalled_or_disconnected_driver_is_reported_explicitly() {
        let (sender, receiver) = mpsc::sync_channel(1);
        assert_eq!(
            wait_for_driver(&receiver, Duration::ZERO),
            Err(AudioError::DriverTimeout)
        );
        sender.send(Ok(())).unwrap();
        assert_eq!(wait_for_driver(&receiver, Duration::ZERO), Ok(()));
        drop(sender);
        assert_eq!(
            wait_for_driver(&receiver, Duration::ZERO),
            Err(AudioError::DriverStopped)
        );
    }

    #[test]
    fn render_callback_refuses_empty_variable_length_list() {
        #[repr(C, align(8))]
        struct EmptyList {
            count: u32,
        }
        let (_, mut consumer) = AudioRing::new(1).unwrap().split();
        let mut empty = EmptyList { count: 0 };
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        // SAFETY: the list contains the documented count field and no buffer
        // elements. The callback must reject it without accessing a buffer.
        let result = unsafe {
            render(
                context,
                ptr::null_mut(),
                ptr::null(),
                0,
                1,
                ptr::from_mut(&mut empty).cast(),
            )
        };
        assert_eq!(result, PARAM_ERROR);
    }

    #[test]
    fn mach_now_ns_is_monotonic() {
        let first = mach_now_ns();
        let second = mach_now_ns();
        assert!(first > 0);
        assert!(second >= first);
    }

    #[test]
    fn measured_duration_lands_in_a_bucket() {
        let (producer, consumer) = AudioRing::new(2).unwrap().split();
        consumer.record_callback_duration_ns(999);
        consumer.record_callback_duration_ns(1_000);
        consumer.record_callback_duration_ns(10_000_000);
        assert_eq!(consumer.underrun_events(), 0);
        assert_eq!(
            producer.diagnostics().callback_duration_buckets,
            [1, 1, 0, 0, 0, 0, 0, 1]
        );
    }

    // With measurement latched off (the default test environment), a render
    // callback must record no duration bucket; the underrun event counter
    // is the only always-on measurement. Skipped when the harness itself
    // was started with XENORA_AUDIO_TRACE=1, where buckets are expected.
    #[test]
    fn render_without_measurement_records_no_duration_bucket() {
        if audio_trace_enabled() {
            return;
        }
        let (producer, mut consumer) = AudioRing::new(2).unwrap().split();
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        let mut data = [0.0f32; 2];
        let mut buffers = AudioBufferList {
            count: 1,
            first: AudioBuffer {
                channels: 2,
                bytes: 8,
                data: data.as_mut_ptr().cast(),
            },
        };
        // SAFETY: valid synchronous callback inputs, as in the tests above.
        unsafe {
            assert_eq!(
                render(context, ptr::null_mut(), ptr::null(), 0, 1, &mut buffers),
                0
            );
            assert_eq!(
                render(context, ptr::null_mut(), ptr::null(), 0, 1, &mut buffers),
                0
            );
        }
        // Both renders starved (the queue was never fed): two underrun
        // events and frames, but still no recorded duration bucket.
        let diagnostics = producer.diagnostics();
        assert_eq!(diagnostics.underrun_events, 2);
        assert_eq!(diagnostics.underrun_frames, 2);
        assert_eq!(
            diagnostics.callback_duration_buckets,
            [0; super::super::CALLBACK_DURATION_BUCKETS]
        );
    }

    #[test]
    fn negotiated_format_must_match_the_requested_layout() {
        let requested = requested_format();
        assert!(negotiated_format_is_usable(&requested));
        // Packed is implied by the byte layout, so float-only also matches.
        let float_only = StreamDescription {
            format_flags: FORMAT_FLAG_FLOAT,
            ..requested
        };
        assert!(negotiated_format_is_usable(&float_only));

        let wrong_rate = StreamDescription {
            sample_rate: 44_100.0,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&wrong_rate));
        let planar = StreamDescription {
            format_flags: requested.format_flags | FORMAT_FLAG_NON_INTERLEAVED,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&planar));
        let big_endian = StreamDescription {
            format_flags: requested.format_flags | FORMAT_FLAG_BIG_ENDIAN,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&big_endian));
        let integer = StreamDescription {
            format_flags: FORMAT_FLAG_PACKED,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&integer));
        let mono = StreamDescription {
            channels_per_frame: 1,
            bytes_per_frame: 4,
            bytes_per_packet: 4,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&mono));
        let short_bits = StreamDescription {
            bits_per_channel: 16,
            ..requested
        };
        assert!(!negotiated_format_is_usable(&short_bits));
    }

    #[test]
    fn zero_frame_callback_leaves_silence_flag_untouched() {
        let (producer, mut consumer) = AudioRing::new(2).unwrap().split();
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        let mut data = [0.0f32; 2];
        let mut buffers = AudioBufferList {
            count: 1,
            first: AudioBuffer {
                channels: 2,
                bytes: 8,
                data: data.as_mut_ptr().cast(),
            },
        };
        let mut flags = 0x4;
        // SAFETY: valid synchronous callback inputs; zero frames are
        // requested, so nothing may be copied, counted or flagged.
        unsafe {
            assert_eq!(
                render(context, &mut flags, ptr::null(), 0, 0, &mut buffers),
                0
            );
        }
        assert_eq!(flags, 0x4);
        assert_eq!(data, [0.0, 0.0]);
        let diagnostics = producer.diagnostics();
        assert_eq!(diagnostics.underrun_frames, 0);
        assert_eq!(diagnostics.underrun_events, 0);
    }

    #[test]
    fn render_callback_refuses_a_two_buffer_list_without_touching_it() {
        #[repr(C)]
        struct TwoBuffers {
            count: u32,
            first: AudioBuffer,
            second: AudioBuffer,
        }
        let (_, mut consumer) = AudioRing::new(1).unwrap().split();
        let mut left = [9.0f32; 1];
        let mut right = [9.0f32; 1];
        let mut list = TwoBuffers {
            count: 2,
            first: AudioBuffer {
                channels: 1,
                bytes: 4,
                data: left.as_mut_ptr().cast(),
            },
            second: AudioBuffer {
                channels: 1,
                bytes: 4,
                data: right.as_mut_ptr().cast(),
            },
        };
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        // SAFETY: the list holds the two buffers its count declares. The
        // negotiated format is interleaved (validated at open), so the
        // callback must refuse a planar list rather than write into a
        // layout it cannot prove.
        let result = unsafe {
            render(
                context,
                ptr::null_mut(),
                ptr::null(),
                0,
                1,
                ptr::from_mut(&mut list).cast(),
            )
        };
        assert_eq!(result, PARAM_ERROR);
        assert_eq!(left, [9.0]);
        assert_eq!(right, [9.0]);
    }
}

// The real-time callback must not allocate. Allocations are counted per
// thread because tests of one binary run in parallel; the thread-local counter
// is const-initialized, so recording an allocation cannot allocate. This
// mirrors the mixer regression guard in
// `crates/xaudio2/tests/mixer_regression.rs` and the readback guard in
// `crates/metal/src/frame.rs`.
#[cfg(test)]
mod render_allocation_tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::ptr;

    use super::*;

    struct CountingAllocator;

    thread_local! {
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    fn record() {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }

    // SAFETY: every method forwards its arguments unchanged to the system
    // allocator and adds only a per-thread counter update that allocates
    // nothing, so recording cannot recurse.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record();
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record();
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            record();
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL: CountingAllocator = CountingAllocator;

    fn counted(work: impl FnOnce()) -> usize {
        ALLOCATIONS.with(|count| count.set(0));
        work();
        ALLOCATIONS.with(Cell::get)
    }

    /// After `warm_render_path` every lazy latch the callback consults is
    /// already initialized, so a thousand fed callbacks (the producer and
    /// consumer both run inside the counted region) must perform exactly zero
    /// heap allocations. The ring is fed one frame per callback, so neither
    /// the underrun counter nor the opt-in xrun logging path runs.
    #[test]
    fn warmed_render_callback_allocates_nothing() {
        warm_render_path();
        let (mut producer, mut consumer) = AudioRing::new(2).unwrap().split();
        let context = ptr::from_mut(&mut consumer).cast::<c_void>();
        let mut data = [MaybeUninit::<f32>::uninit(); 2];
        let mut buffers = AudioBufferList {
            count: 1,
            first: AudioBuffer {
                channels: 2,
                bytes: 8,
                data: data.as_mut_ptr().cast(),
            },
        };
        let allocations = counted(|| {
            for _ in 0..1_000 {
                assert_eq!(producer.push_interleaved(&[0.25, -0.5]), Ok(1));
                // SAFETY: valid synchronous callback inputs; the buffer holds
                // one writable interleaved stereo frame.
                assert_eq!(
                    unsafe { render(context, ptr::null_mut(), ptr::null(), 0, 1, &mut buffers) },
                    0
                );
            }
        });
        assert_eq!(allocations, 0, "the render callback must not allocate");
        assert_eq!(producer.diagnostics().underrun_events, 0);
    }
}
