// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest-callable graphics command path exported from `xenora_graphics.dll`.
//!
//! The D3D12-style runtime in [`crate::graphics`] is complete, but a guest
//! program could not reach it: the only guest-reachable path was the rigid
//! `xenora_fixture.dll!SubmitGuestDraw` helper, which created its own
//! objects and issued one fixed three-vertex draw. This module exposes the
//! real command path to guest code: device, queue, allocator, command list,
//! buffer and render-target resources, state binding, draws, execution,
//! framebuffer readback, timeline fences and ordered destruction. A guest can also bind a
//! texture: descriptor heaps, shader resource views, samplers and root
//! signatures are reachable from guest code, and the service computes every
//! descriptor handle so that the guest never sees a host pointer.
//!
//! Every export uses the Win64 calling convention and returns an `HRESULT`
//! in `RAX`. Object handles are opaque generation-checked `u64` values that
//! the guest passes back exactly as it received them; out-parameters are
//! guest pointers. A recoverable misuse is reported as a failure `HRESULT`,
//! never as a guest fault, so a bad argument cannot stop the guest.

use super::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::ExitReason;
use crate::graphics::{
    CommandListType, D3D12_FILTER_MIN_MAG_MIP_POINT, D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
    D3D12_TEXTURE_ADDRESS_MODE_MIRROR, D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
    DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM, DXGI_FORMAT_BC7_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DescriptorRange, DescriptorRangeType,
    GraphicsBackendId, GraphicsContext, GraphicsError, GraphicsHandle, IndexFormat, ResourceDesc,
    ResourceDimension, ResourceStates, RootParameter, RootSignatureDesc, SamplerDesc,
    ShaderResourceViewDesc, ShaderVisibility, SrvDimension,
};
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::HResult;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

const MODULE: &str = "xenora_graphics.dll";
const ERROR_TIMEOUT: u32 = 1460;

/// The smallest vertex stride the runtime accepts: one `float4` position.
/// A flat draw reads one `float4` position per vertex at the bound stride, so
/// a flat guest may bind 16-byte records. A textured draw reads the texture
/// coordinate that follows each position and needs a stride of at least 32
/// bytes.
const MIN_VERTEX_STRIDE: usize = 16;
/// The largest viewport the guest may ask for.
const MAX_VIEWPORT_DIMENSION: u32 = 4096;
/// Backend id of the deterministic software reference rasteriser.
const BACKEND_SOFTWARE_REFERENCE: u32 = 0;
/// Backend id of the native Metal backend.
const BACKEND_METAL_NATIVE: u32 = 1;
/// The `D3D12_DESCRIPTOR_HEAP_TYPE` of a heap of shader resource views,
/// constant buffers and unordered access views.
const HEAP_TYPE_CBV_SRV_UAV: u32 = 0;
/// The `D3D12_DESCRIPTOR_HEAP_TYPE` of a heap of samplers.
const HEAP_TYPE_SAMPLER: u32 = 1;
/// The address mode the guest ABI calls clamp addressing. The D3D12 code for
/// the same mode, `D3D12_TEXTURE_ADDRESS_MODE_CLAMP`, is accepted as well.
const SAMPLER_ADDRESS_CLAMP: u32 = 1;

/// `S_OK`.
fn ok() -> u64 {
    HResult::OK.guest_return()
}

/// `E_INVALIDARG`.
fn invalid_arg() -> u64 {
    HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return()
}

/// `E_ACCESSDENIED`.
fn access_denied() -> u64 {
    HResult::from_win32(ERROR_ACCESS_DENIED).guest_return()
}

/// The `HRESULT` a runtime error maps to.
fn hresult(error: &GraphicsError) -> u64 {
    match error {
        GraphicsError::InvalidDeviceHandle
        | GraphicsError::InvalidQueueHandle
        | GraphicsError::InvalidAllocatorHandle
        | GraphicsError::InvalidCommandListHandle
        | GraphicsError::InvalidFenceHandle
        | GraphicsError::InvalidResourceHandle
        | GraphicsError::InvalidScissorRect
        | GraphicsError::CopyOutOfRange
        | GraphicsError::CopyResourceMismatch
        | GraphicsError::InvalidGpuAddress
        | GraphicsError::GpuAddressConflict
        | GraphicsError::GpuAddressNotMapped => invalid_arg(),
        GraphicsError::ResourceLifetimeViolation | GraphicsError::SubmissionFailed => {
            access_denied()
        }
        GraphicsError::FenceTimeout { .. } => HResult::from_win32(ERROR_TIMEOUT).guest_return(),
        _ => HResult::FAIL.guest_return(),
    }
}

/// Whether an error means the handle the guest passed does not name an
/// object of the expected kind.
fn is_invalid_handle(error: &GraphicsError) -> bool {
    matches!(
        error,
        GraphicsError::InvalidDeviceHandle
            | GraphicsError::InvalidQueueHandle
            | GraphicsError::InvalidAllocatorHandle
            | GraphicsError::InvalidCommandListHandle
            | GraphicsError::InvalidFenceHandle
            | GraphicsError::InvalidResourceHandle
    )
}

/// The `HRESULT` a binding error maps to. An invalid descriptor, an
/// unsupported value or an invalid handle is `E_INVALIDARG`, a lifetime
/// violation is `E_ACCESSDENIED`, and any other error is `E_FAIL`.
fn binding_hresult(error: &GraphicsError) -> u64 {
    match error {
        GraphicsError::InvalidDescriptor
        | GraphicsError::DescriptorRangeBeyondCapacity { .. }
        | GraphicsError::Unsupported(_) => invalid_arg(),
        GraphicsError::ResourceLifetimeViolation => access_denied(),
        _ => hresult(error),
    }
}

/// The handle values a guest argument may name: the value itself, and, when
/// the value does not name an object, the handle stored at that address.
/// The second form lets a guest pass a pointer to a handle slot.
fn handle_candidates(raw: u64, memory: &GuestMemory) -> Vec<u64> {
    let mut candidates = vec![raw];
    if raw != 0
        && let Ok(stored) = memory.read_u64(raw)
        && stored != raw
    {
        candidates.push(stored);
    }
    candidates
}

/// Run `op` with the handle the guest passed, reporting the error of the
/// last candidate when none of them names an object.
fn with_handle<T>(
    raw: u64,
    memory: &GuestMemory,
    missing: GraphicsError,
    mut op: impl FnMut(GraphicsHandle) -> Result<T, GraphicsError>,
) -> Result<T, GraphicsError> {
    let mut last = missing;
    for candidate in handle_candidates(raw, memory) {
        match op(GraphicsHandle::from_u64(candidate)) {
            Ok(value) => return Ok(value),
            Err(error) => {
                if is_invalid_handle(&error) {
                    last = error;
                    continue;
                }
                return Err(error);
            }
        }
    }
    Err(last)
}

/// A descriptor heap the guest created, remembered so that a slot can be
/// checked against the heap's own descriptor count before a descriptor is
/// written or a table is bound.
#[derive(Clone, Copy)]
struct GuestHeap {
    /// The `D3D12_DESCRIPTOR_HEAP_TYPE` the heap was created with.
    heap_type: u32,
    /// The number of descriptors the heap holds.
    num_descriptors: u32,
    /// The device that created the heap.
    device: u64,
}

/// The descriptor heaps of every live graphics context, keyed by the
/// context's address and the heap's handle. The weak reference keeps the
/// context's allocation, and so its address, reserved while the entry lives.
type HeapRegistry = HashMap<(usize, u64), (Weak<Mutex<GraphicsContext>>, GuestHeap)>;

/// The registry of the descriptor heaps the guest created.
fn heap_registry() -> &'static Mutex<HeapRegistry> {
    static REGISTRY: OnceLock<Mutex<HeapRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The address of a context's graphics state, which names it uniquely while
/// its allocation lives.
fn context_address(state: &Arc<ServicesState>) -> usize {
    Arc::as_ptr(&state.graphics) as *const () as usize
}

/// Remember a heap the guest created.
fn remember_heap(state: &Arc<ServicesState>, heap: GraphicsHandle, info: GuestHeap) {
    let key = (context_address(state), heap.to_u64());
    let Ok(mut registry) = heap_registry().lock() else {
        return;
    };
    // Prune heaps of dead contexts (known_heap treats them as absent);
    // without this they retire only if the same heap is looked up again.
    registry.retain(|_, (context, _)| context.strong_count() > 0);
    registry.insert(key, (Arc::downgrade(&state.graphics), info));
}

/// Forget a heap the guest destroyed.
fn forget_heap(state: &Arc<ServicesState>, heap: GraphicsHandle) {
    let key = (context_address(state), heap.to_u64());
    let Ok(mut registry) = heap_registry().lock() else {
        return;
    };
    registry.remove(&key);
}

/// What the guest created a descriptor heap as, if the handle names a heap
/// of this context.
fn known_heap(state: &Arc<ServicesState>, heap: GraphicsHandle) -> Option<GuestHeap> {
    let key = (context_address(state), heap.to_u64());
    let mut registry = heap_registry().lock().ok()?;
    let alive = registry
        .get(&key)
        .is_some_and(|(context, _)| context.strong_count() > 0);
    if !alive {
        registry.remove(&key);
        return None;
    }
    registry.get(&key).map(|(_, info)| *info)
}

/// The descriptor heap a guest argument names, together with what the guest
/// created it as. The argument may be the handle itself or a guest pointer
/// to a handle slot.
fn named_heap(
    state: &Arc<ServicesState>,
    raw: u64,
    memory: &GuestMemory,
) -> Option<(GraphicsHandle, GuestHeap)> {
    handle_candidates(raw, memory)
        .into_iter()
        .find_map(|candidate| {
            let handle = GraphicsHandle::from_u64(candidate);
            known_heap(state, handle).map(|info| (handle, info))
        })
}

/// The D3D12 address mode a guest address mode names, if it names one that
/// the runtime supports.
fn guest_address_mode(value: u32) -> Option<u32> {
    match value {
        SAMPLER_ADDRESS_CLAMP | D3D12_TEXTURE_ADDRESS_MODE_CLAMP => {
            Some(D3D12_TEXTURE_ADDRESS_MODE_CLAMP)
        }
        D3D12_TEXTURE_ADDRESS_MODE_MIRROR | D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE => Some(value),
        _ => None,
    }
}

/// The shared graphics runtime, locked for one call.
fn lock_graphics(
    state: &Arc<ServicesState>,
) -> Result<MutexGuard<'_, GraphicsContext>, ExitReason> {
    state
        .graphics
        .lock()
        .map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))
}

/// Check the output slot before any object is created, so a call that cannot
/// hand its handle back does not leak the object it made.
fn writable_out(memory: &GuestMemory, out: u64) -> bool {
    memory.check_write(out, 8).is_ok()
}

include!("graphics_parts/create_core.rs");

include!("graphics_parts/textures.rs");

include!("graphics_parts/descriptors.rs");

include!("graphics_parts/recording_submit.rs");

include!("graphics_parts/gpu_address.rs");

include!("graphics_parts/destroys.rs");

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    macro_rules! export {
        ($name:literal, $service:path) => {{
            let state = Arc::clone(state);
            registry.register(MODULE, $name, move |args, _cpu, memory| {
                $service(&state, args, memory)
            });
            registry.set_status(MODULE, $name, ServiceStatus::Implemented);
        }};
    }

    export!("XenoraCreateDevice", xenora_create_device);
    export!("XenoraCreateCommandQueue", xenora_create_command_queue);
    export!("XenoraCreateFence", xenora_create_fence);
    export!("XenoraQueueWait", xenora_queue_wait);
    export!("XenoraQueueSignal", xenora_queue_signal);
    export!(
        "XenoraGetFenceCompletedValue",
        xenora_get_fence_completed_value
    );
    export!("XenoraDestroyFence", xenora_destroy_fence);
    export!(
        "XenoraCreateCommandAllocator",
        xenora_create_command_allocator
    );
    export!("XenoraCreateCommandList", xenora_create_command_list);
    export!("XenoraCreateBuffer", xenora_create_buffer);
    export!("XenoraCreateRenderTarget", xenora_create_render_target);
    export!("XenoraCreateTexture2D", xenora_create_texture2d);
    export!(
        "XenoraCreateTexture2DFromDesc",
        xenora_create_texture2d_from_desc
    );
    export!(
        "XenoraCreateShaderResourceViewFromDesc",
        xenora_create_shader_resource_view_from_desc
    );
    export!("XenoraCreateDescriptorHeap", xenora_create_descriptor_heap);
    export!("XenoraCopyDescriptors", xenora_copy_descriptors);
    export!(
        "XenoraCopyDescriptorsSimple",
        xenora_copy_descriptors_simple
    );
    export!(
        "XenoraGetDescriptorHandleIncrementSize",
        xenora_get_descriptor_handle_increment_size
    );
    export!(
        "XenoraCreateShaderResourceView",
        xenora_create_shader_resource_view
    );
    export!("XenoraCreateSampler", xenora_create_sampler);
    export!(
        "XenoraCreateSamplerFromDesc",
        xenora_create_sampler_from_desc
    );
    export!("XenoraCreateRootSignature", xenora_create_root_signature);
    export!(
        "XenoraCreateRootSignatureRts0",
        xenora_create_root_signature_rts0
    );
    export!("XenoraSetDescriptorHeaps", xenora_set_descriptor_heaps);
    export!(
        "XenoraSetGraphicsRootSignature",
        xenora_set_graphics_root_signature
    );
    export!(
        "XenoraSetGraphicsRootDescriptorTable",
        xenora_set_graphics_root_descriptor_table
    );
    export!("XenoraSetVertexBuffer", xenora_set_vertex_buffer);
    export!("XenoraSetIndexBuffer", xenora_set_index_buffer);
    export!("XenoraSetRenderTarget", xenora_set_render_target);
    export!("XenoraSetViewport", xenora_set_viewport);
    export!("XenoraDraw", xenora_draw);
    export!("XenoraDrawIndexed", xenora_draw_indexed);
    export!("XenoraCloseCommandList", xenora_close_command_list);
    export!("XenoraResetCommandList", xenora_reset_command_list);
    export!(
        "XenoraResetCommandAllocator",
        xenora_reset_command_allocator
    );
    export!("XenoraExecuteCommandLists", xenora_execute_command_lists);
    export!("XenoraReadbackResource", xenora_readback_resource);
    export!("XenoraGetLastFrameInfo", xenora_get_last_frame_info);
    export!("XenoraReserveGpuAddress", xenora_reserve_gpu_address);
    export!("XenoraMapGpuAddress", xenora_map_gpu_address);
    export!("XenoraUnmapGpuAddress", xenora_unmap_gpu_address);
    export!("XenoraReleaseGpuAddress", xenora_release_gpu_address);
    export!("XenoraTranslateGpuAddress", xenora_translate_gpu_address);
    export!(
        "XenoraDestroyDescriptorHeap",
        xenora_destroy_descriptor_heap
    );
    export!("XenoraDestroyRootSignature", xenora_destroy_root_signature);
    export!("XenoraDestroyResource", xenora_destroy_resource);
    export!("XenoraDestroyCommandList", xenora_destroy_command_list);
    export!(
        "XenoraDestroyCommandAllocator",
        xenora_destroy_command_allocator
    );
    export!("XenoraDestroyCommandQueue", xenora_destroy_command_queue);
    export!("XenoraDestroyDevice", xenora_destroy_device);
}

include!("graphics_parts/tests.rs");
