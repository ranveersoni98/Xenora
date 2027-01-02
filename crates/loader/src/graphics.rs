// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-facing D3D12-style Graphics Runtime Interfaces for Xenora.
//!
//! Provides typed guest graphics objects, handle management, resource validation,
//! command recording, and backend execution dispatch.
//!
//! Architecturally maps guest concepts:
//! - Guest Device (`ID3D12Device` / test device) -> `GraphicsDevice`
//! - Guest Command Queue (`ID3D12CommandQueue`) -> `GraphicsCommandQueue`
//! - Guest Command Allocator (`ID3D12CommandAllocator`) -> `GraphicsCommandAllocator`
//! - Guest Command List (`ID3D12GraphicsCommandList`) -> `GraphicsCommandList`
//! - Guest Resource (Buffer/Texture) -> `GraphicsResource`
//! - Guest Swap Chain / Present -> Frame presentation & framebuffer readback.

use crate::memory::{GuestMemory, MemoryError};
use crate::root_signature_codec::{
    self, Binding, Parameter as Rts0Parameter, Range as Rts0Range,
    RootSignature as Rts0RootSignature,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use xenora_shader::GraphicsAbi;

const MAX_FENCES: usize = 16;
const MAX_QUEUE_WAITS: usize = 8;
const MAX_FENCE_WAIT: Duration = Duration::from_secs(1);
const MAX_FENCE_EVENTS: usize = 256;

mod ray_build;
include!("graphics/handles.rs");
include!("graphics/pipelines.rs");
include!("graphics/lru.rs");
include!("graphics/pump_v33.rs");
include!("graphics/pump_v36.rs");
include!("graphics/guest_exec.rs");
include!("graphics/creation.rs");
include!("graphics/waits.rs");
include!("graphics/resources.rs");
include!("graphics/recording.rs");
include!("graphics/lifecycle.rs");
include!("graphics/presentation.rs");
include!("graphics/submit_sync.rs");
include!("graphics/textured_execute.rs");
include!("graphics/decode_helpers.rs");
/// Top-left fill rule of the draw-composition mask (#1777).
pub mod frame;

#[cfg(test)]
mod coverage_tests;

include!("graphics/tests_tail.rs");
include!("phoenix_v44_graphics.rs");
