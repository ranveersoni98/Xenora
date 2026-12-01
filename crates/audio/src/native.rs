// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal AudioToolbox bindings for the default macOS output audio unit.
//! ABI declarations are derived from the public Apple SDK AudioToolbox and
//! CoreAudioTypes headers. No input device or third-party runtime is involved.

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    AudioConsumer, AudioDiagnostics, AudioError, AudioProducer, AudioRing, DEFAULT_CAPACITY_FRAMES,
    SAMPLE_RATE,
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
    fn AudioUnitInitialize(unit: AudioUnit) -> i32;
    fn AudioUnitUninitialize(unit: AudioUnit) -> i32;
    fn AudioOutputUnitStart(unit: AudioUnit) -> i32;
    fn AudioOutputUnitStop(unit: AudioUnit) -> i32;
}

const INPUT_SCOPE: u32 = 1;
const STREAM_FORMAT: u32 = 8;
const SET_RENDER_CALLBACK: u32 = 23;
const OUTPUT_IS_SILENCE: u32 = 1 << 4;
const PARAM_ERROR: i32 = -50;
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
        status("AudioComponentInstanceNew", unsafe {
            AudioComponentInstanceNew(component, &mut unit)
        })?;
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
        let format = StreamDescription {
            sample_rate: f64::from(SAMPLE_RATE),
            format_id: u32::from_be_bytes(*b"lpcm"),
            // Native-endian (little-endian ARM64) packed IEEE float.
            format_flags: 1 | (1 << 3),
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };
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
        Ok(self)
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
    let samples = frames as usize * 2;
    if buffer.channels != 2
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
    if !flags.is_null() {
        // SAFETY: the callback's optional flag pointer is writable for this call.
        unsafe {
            if copied == 0 {
                *flags |= OUTPUT_IS_SILENCE;
            } else {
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
}
