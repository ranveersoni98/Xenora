// SPDX-License-Identifier: GPL-3.0-or-later

//! Versioned C interface for the native macOS application (see `include/xenora.h`).
//!
//! Sessions are opaque 64-bit handles: the low 32 bits index a slot and the high
//! 32 bits hold that slot's generation, so a stale handle never reaches a reused slot.
//! Every exported function catches panics and reports them as `XENORA_INTERNAL_ERROR`.

mod frame_loop;
mod host_memory;
mod input;
mod input_recognize;

use frame_loop::FrameLoop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use xenora_loader::startup::{StartupLayout, run_synthetic_startup};
use xenora_loader::{
    ExitReason, ImportRegistry, ParsedPe, ProbeConfig, Register, compat_report_error_json,
    compat_report_json, probe_pe_bytes,
};
use xenora_metal::{MetalRgba8Texture, MetalRgba8TextureDesc, NativeCompute, Rgba8MipLevel};
use xenora_shader::{Architecture, PIXEL_ENTRY_POINT, VERTEX_ENTRY_POINT, compile_graphics};

pub const XENORA_ABI_VERSION: u32 = 1;

pub const XENORA_OK: i32 = 0;
pub const XENORA_INVALID_ARGUMENT: i32 = 1;
pub const XENORA_INVALID_HANDLE: i32 = 2;
pub const XENORA_VERSION_MISMATCH: i32 = 3;
pub const XENORA_INTERNAL_ERROR: i32 = 4;
pub const XENORA_PE_ERROR: i32 = 5;
pub const XENORA_LIMIT_EXCEEDED: i32 = 6;
pub const XENORA_BUFFER_TOO_SMALL: i32 = 7;
pub const XENORA_EXECUTION_FAILED: i32 = 8;
pub const XENORA_INVALID_STATE: i32 = 9;
pub const XENORA_FILE_NOT_FOUND: i32 = 10;
pub const XENORA_ACCESS_DENIED: i32 = 11;
pub const XENORA_IO_ERROR: i32 = 12;

pub const XENORA_LOOP_NONE: u32 = 0;
pub const XENORA_LOOP_RUNNING: u32 = frame_loop::RUNNING;
pub const XENORA_LOOP_PAUSED: u32 = frame_loop::PAUSED;
pub const XENORA_LOOP_FINISHED: u32 = frame_loop::FINISHED;
pub const XENORA_LOOP_STOPPED: u32 = frame_loop::STOPPED;
pub const XENORA_LOOP_FAILED: u32 = frame_loop::FAILED;
pub const XENORA_FRAME_LOOP_MAX_FRAMES: u32 = frame_loop::MAX_FRAMES;
pub const XENORA_NO_FRAME: u32 = u32::MAX;

pub const XENORA_INPUT_NONE: u32 = 0;
pub const XENORA_INPUT_RIGHT: u32 = 1 << 0;
pub const XENORA_INPUT_LEFT: u32 = 1 << 1;
pub const XENORA_INPUT_UP: u32 = 1 << 2;
pub const XENORA_INPUT_DOWN: u32 = 1 << 3;
pub const XENORA_INPUT_ACTION_A: u32 = 1 << 4;
pub const XENORA_INPUT_ACTION_B: u32 = 1 << 5;

pub const XENORA_XINPUT_GAMEPAD_DPAD_UP: u16 = 0x0001;
pub const XENORA_XINPUT_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
pub const XENORA_XINPUT_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
pub const XENORA_XINPUT_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
pub const XENORA_XINPUT_GAMEPAD_START: u16 = 0x0010;
pub const XENORA_XINPUT_GAMEPAD_BACK: u16 = 0x0020;
pub const XENORA_XINPUT_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
pub const XENORA_XINPUT_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
pub const XENORA_XINPUT_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
pub const XENORA_XINPUT_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
pub const XENORA_XINPUT_GAMEPAD_A: u16 = 0x1000;
pub const XENORA_XINPUT_GAMEPAD_B: u16 = 0x2000;
pub const XENORA_XINPUT_GAMEPAD_X: u16 = 0x4000;
pub const XENORA_XINPUT_GAMEPAD_Y: u16 = 0x8000;

pub use frame_loop::ControllerInput as xenora_controller_input;
pub use frame_loop::InputState as xenora_input_state;
pub use frame_loop::XINPUT_BATTERY_LEVEL_UNKNOWN as XENORA_XINPUT_BATTERY_LEVEL_UNKNOWN;
pub use frame_loop::XINPUT_BATTERY_STATE_CHARGING as XENORA_XINPUT_BATTERY_STATE_CHARGING;
pub use frame_loop::XINPUT_BATTERY_STATE_DISCHARGING as XENORA_XINPUT_BATTERY_STATE_DISCHARGING;
pub use frame_loop::XINPUT_BATTERY_STATE_FULL as XENORA_XINPUT_BATTERY_STATE_FULL;
pub use frame_loop::XINPUT_BATTERY_STATE_UNKNOWN as XENORA_XINPUT_BATTERY_STATE_UNKNOWN;
pub use frame_loop::XINPUT_FEATURE_VIBRATION as XENORA_XINPUT_FEATURE_VIBRATION;
pub use frame_loop::XInputBattery as xenora_xinput_battery;
pub use frame_loop::XInputSnapshot as xenora_xinput_state;
pub use frame_loop::XInputVibration as xenora_xinput_vibration;
pub use host_memory::{
    HostMemory as xenora_host_memory, XENORA_HOST_MEMORY_COMPRESSED,
    XENORA_HOST_MEMORY_PEAK_FOOTPRINT, XENORA_HOST_MEMORY_PHYSICAL_FOOTPRINT,
    XENORA_HOST_MEMORY_PURGEABLE_VOLATILE, XENORA_HOST_MEMORY_RESIDENT,
};
pub use input::*;
pub use input_recognize::*;

pub const XENORA_FIXTURE_FRAME_WIDTH: u32 = 4;
pub const XENORA_FIXTURE_FRAME_HEIGHT: u32 = 3;
const FRAME_BYTES: usize = (XENORA_FIXTURE_FRAME_WIDTH * XENORA_FIXTURE_FRAME_HEIGHT * 4) as usize;

/// Upper bound on simultaneously live sessions.
const MAX_SESSIONS: usize = 64;

const FIXTURE: &[u8] = include_bytes!("../../../fixtures/pe/trusted-runner.exe");

pub const XENORA_NO_RESOURCE: u64 = 0;
pub const XENORA_RESOURCE_TYPE_TEXTURE_2D: u32 = 1;
pub const XENORA_RESOURCE_TYPE_BUFFER: u32 = 2;
const MAX_RESOURCES_PER_SESSION: usize = 256;

pub const XENORA_AUDIO_FORMAT_PCM_S16LE: u32 = 1;
pub const XENORA_AUDIO_FORMAT_PCM_F32LE: u32 = 2;

pub struct AudioSubsystem {
    pub sample_rate: u32,
    pub channels: u32,
    pub format: u32,
    pub queue: std::collections::VecDeque<u8>,
    pub max_capacity_bytes: usize,
    pub volume: f32,
    pub muted: bool,
    pub underruns: u32,
    pub total_submitted_bytes: u64,
}

impl Default for AudioSubsystem {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            channels: 2,
            format: XENORA_AUDIO_FORMAT_PCM_S16LE,
            queue: std::collections::VecDeque::new(),
            max_capacity_bytes: 65536 * 4,
            volume: 1.0,
            muted: false,
            underruns: 0,
            total_submitted_bytes: 0,
        }
    }
}

impl AudioSubsystem {
    fn frame_bytes(&self) -> usize {
        let sample_bytes = if self.format == XENORA_AUDIO_FORMAT_PCM_F32LE {
            4
        } else {
            2
        };
        sample_bytes * self.channels as usize
    }

    pub fn submit(&mut self, bytes: &[u8]) {
        self.total_submitted_bytes = self
            .total_submitted_bytes
            .saturating_add(bytes.len() as u64);
        // Only the newest bytes can survive in the bounded queue. Skip an
        // oversized submission's discarded prefix before copying any samples.
        let retained = &bytes[bytes.len().saturating_sub(self.max_capacity_bytes)..];
        let available_for_old = self.max_capacity_bytes - retained.len();
        let discard = self.queue.len().saturating_sub(available_for_old);
        self.queue.drain(..discard);
        self.queue.extend(retained.iter().copied());
    }

    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let usable = out.len().min(self.queue.len());
        let count = usable - usable % self.frame_bytes();
        let drained = &mut out[..count];
        let (first, second) = self.queue.as_slices();
        let first_count = first.len().min(count);
        drained[..first_count].copy_from_slice(&first[..first_count]);
        drained[first_count..].copy_from_slice(&second[..count - first_count]);
        self.queue.drain(..count);
        self.apply_playback_controls(drained);
        count
    }

    fn apply_playback_controls(&self, pcm: &mut [u8]) {
        if self.muted {
            pcm.fill(0);
            return;
        }
        if self.format == XENORA_AUDIO_FORMAT_PCM_S16LE {
            if self.volume == 1.0 {
                return;
            }
            for chunk in pcm.as_chunks_mut::<2>().0 {
                let sample = i16::from_le_bytes(*chunk);
                let scaled = f32::from(sample) * self.volume;
                *chunk = (scaled.clamp(-32768.0, 32767.0) as i16).to_le_bytes();
            }
        } else {
            for chunk in pcm.as_chunks_mut::<4>().0 {
                let sample = f32::from_le_bytes(*chunk);
                let scaled = if sample.is_finite() {
                    (sample * self.volume).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                *chunk = scaled.to_le_bytes();
            }
        }
    }

    fn render(&mut self, out: &mut [u8]) -> usize {
        let supplied = self.read(out);
        if supplied < out.len() {
            out[supplied..].fill(0);
            self.underruns = self.underruns.saturating_add(1);
        }
        supplied
    }
}

pub const XENORA_NO_FILE: u64 = 0;
pub const XENORA_SEEK_SET: u32 = 0;
pub const XENORA_SEEK_CUR: u32 = 1;
pub const XENORA_SEEK_END: u32 = 2;
const MAX_VFS_FILES_PER_SESSION: usize = 64;

pub struct VfsFileSlot {
    pub generation: u32,
    pub path: String,
    pub data: Vec<u8>,
    pub position: usize,
    pub flags: u32,
}

pub struct VfsSubsystem {
    pub root: std::path::PathBuf,
    pub files: Vec<VfsFileSlot>,
}

impl Default for VfsSubsystem {
    fn default() -> Self {
        let mut root = std::path::PathBuf::from("fixtures/assets");
        if !root.exists() {
            let candidate = std::env::var("CARGO_MANIFEST_DIR")
                .map(|dir| std::path::PathBuf::from(dir).join("../../fixtures/assets"))
                .unwrap_or_default();
            if candidate.exists() {
                root = candidate;
            }
        }
        if !root.exists() {
            let candidate = std::path::PathBuf::from("../../fixtures/assets");
            if candidate.exists() {
                root = candidate;
            }
        }
        Self {
            root,
            files: Vec::new(),
        }
    }
}

impl VfsSubsystem {
    pub fn sanitize_path(&self, rel_path: &str) -> Result<std::path::PathBuf, i32> {
        if rel_path.is_empty() || rel_path.contains('\0') {
            return Err(XENORA_INVALID_ARGUMENT);
        }
        let p = std::path::Path::new(rel_path);
        if p.is_absolute() {
            return Err(XENORA_INVALID_ARGUMENT);
        }
        for component in p.components() {
            match component {
                std::path::Component::ParentDir => return Err(XENORA_INVALID_ARGUMENT),
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    return Err(XENORA_INVALID_ARGUMENT);
                }
                _ => {}
            }
        }
        let full_path = self.root.join(p);
        Ok(full_path)
    }
}

#[derive(Clone)]
struct SendSyncTexture(MetalRgba8Texture);
// SAFETY: Apple Metal textures are thread-safe native GPU resources.
unsafe impl Send for SendSyncTexture {}
unsafe impl Sync for SendSyncTexture {}

pub struct ResourceSlot {
    pub generation: u32,
    pub resource_type: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    metal_texture: Option<SendSyncTexture>,
    pub in_flight: u32,
    pub retired: bool,
}

struct Slot {
    /// Odd while live, even while free; starts at 0 so the first handle is never 0.
    generation: u32,
    /// The session's persistent frame loop, if one was started.
    frame_loop: Option<Arc<FrameLoop>>,
    /// The session's host input router (Campaign F, #942).
    input: input::InputHost,
    /// Persistent GPU resources owned by this session (Gate 5, #279).
    resources: Vec<ResourceSlot>,
    /// Bounded audio subsystem (Gate 6, #284).
    audio: AudioSubsystem,
    /// Virtual filesystem sandboxed subsystem (Gate 6, #284).
    vfs: VfsSubsystem,
    /// Loaded asset bytes staged in the session.
    staged_asset: Vec<u8>,
}

static SESSIONS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

/// Lock the process-global session table, recovering from poisoning.
///
/// A panic while the lock is held poisons it. Recovering here means one faulty
/// session cannot permanently disable every other session in the process.
fn sessions() -> std::sync::MutexGuard<'static, Vec<Slot>> {
    SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn guarded(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(XENORA_INTERNAL_ERROR)
}

fn split(handle: u64) -> (usize, u32) {
    ((handle & 0xFFFF_FFFF) as usize, (handle >> 32) as u32)
}

fn is_live(slots: &[Slot], handle: u64) -> bool {
    let (index, generation) = split(handle);
    slots
        .get(index)
        .is_some_and(|slot| slot.generation == generation && generation % 2 == 1)
}

include!("lib_parts/guest_abi.rs");

include!("lib_parts/trusted_fixture.rs");

include!("lib_parts/resources.rs");

include!("lib_parts/audio_vfs.rs");

include!("lib_parts/inspection.rs");

#[cfg(test)]
mod tests {
    include!("lib_parts/tests.rs");
}
