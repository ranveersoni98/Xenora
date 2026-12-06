# Desktop `d3d12.dll` runtime: device, command lists, fences (in progress)

Xenora implements a first slice of the public desktop Direct3D 12 API on top
of the Xenora DXBC reference interpreter. This document states precisely
what is implemented, how the Win64 COM ABI is handled, and what remains open.

## Implemented surface (Class D: implemented, synthetically exercised)

- `d3d12.dll!D3D12CreateDevice` (feature levels 11_0 through 12_1, exact
  IID validation) and `D3D12GetDebugInterface` (`ID3D12Debug` with
  `EnableDebugLayer`).
- `ID3D12Device`: command queue/allocator/list/fence creation, committed
  resources on `DEFAULT`/`UPLOAD`/`READBACK` heaps, descriptor heaps,
  root signatures decoded from real `RTS0` blobs through the existing
  root signature codec, compute pipeline state creation with eager DXBC
  validation, `GetCopyableFootprints` with the documented 256-byte row
  pitch and 512-byte placement alignment, constant/shader/unordered
  access view creation into `CBV_SRV_UAV` heaps.
- `ID3D12Resource`: `Map`/`Unmap` restricted to upload and readback heaps
  (`DEFAULT` fails with `E_INVALIDARG` as documented), synthetic 256-aligned
  GPU virtual addresses, `GetDesc`/`GetGPUVirtualAddress`.
- `ID3D12Device::CreateGraphicsPipelineState`: eager DXBC validation of
  the vertex and pixel stages through `validate_graphics_stage`, input
  layout elements decoded from guest memory and validated against the
  vertex-shader input signature (a mismatched layout fails creation, as
  documented), rasterizer cull/front-face state, render-target formats
  and the render-target write mask. The desc-struct offsets are pinned
  by static assertions in the witness fixture at the documented x64
  layout. `CreateRenderTargetView` writes views into `RTV` heaps.
- `ID3D12GraphicsCommandList`: recording of pipeline/root/constant/table/
  direct bindings, `ResourceBarrier` transitions, buffer copies and
  `Dispatch`; `Close`/`Reset` lifecycle. Graphics recording covers
  `OMSetRenderTargets`, `RSSetViewports`, `ClearRenderTargetView`,
  `IASetVertexBuffers`, `IASetPrimitiveTopology`, graphics root constants,
  `DrawInstanced` and `CopyTextureRegion` for full-resource copies between
  a texture and a linear buffer footprint at the documented row pitch.
- `ID3D12CommandQueue::ExecuteCommandLists` validates that lists are closed,
  validates barrier before-states and copy/dispatch resource states, runs
  compute dispatches through `xenora_dxbc::interp::execute_compute_bound`
  with constant/SRV/UAV apertures bound per the root signature, applies
  copies, and retires allocators. `Signal`/`Wait` ordering is enforced.
  Graphics execution gathers input-assembler streams from the bound
  vertex buffers per the input layout, runs the vertex and pixel stages
  through `xenora_dxbc::interp::render_bound` with root constant buffers
  bound per the root signature, and commits the rasterized color output
  to the render-target resource — with the barrier state machine enforced
  (`RENDER_TARGET` for drawing and clearing, `COPY_SOURCE`/`COPY_DEST`
  for texture copies).
- `ID3D12Fence`: CPU and queue signals with `SetEventOnCompletion` wired to
  real guest event objects so `WaitForSingleObject` wakes waiters.

## Win64 `sret` ABI conventions

Methods returning structures larger than 8 bytes by value (`GetDesc` on
resources, `GetResourceAllocationInfo`, `GetCopyableFootprints` layouts)
receive a hidden return pointer in `RCX`, shifting `this` into `RDX` and
subsequent arguments further right — verified empirically below, after an
earlier draft of this implementation placed the pointer in `RDX` and the
witness caught the mismatch.
`D3D12_CPU_DESCRIPTOR_HANDLE` and `D3D12_GPU_DESCRIPTOR_HANDLE` are 8-byte
trivially-copyable structs and are returned in `RAX` with no hidden pointer,
matching the clang `x86_64-pc-windows` behaviour the witness toolchain
produces. This is verified empirically: the witness is compiled by clang
with `--target=x86_64-pc-windows-msvc`, treats both descriptor-handle
getters as ordinary scalar-returning calls, and the returned heap-start
values round-trip correctly through view creation, table binding and the
verified dispatch output — a hidden-pointer (`sret`) convention would
misread the handle and fail those checks. The larger-than-8-byte
`D3D12_RESOURCE_DESC` getter follows the hidden-`RCX`-pointer convention
with `this` in `RDX`; the witness exercises it through a
plain-function-pointer vtable call compiled by clang and roundtrips the
texture dimension, extent and format exactly.

## Verification so far

- `fixtures/pe/d3d12-runtime/witness.exe` is an original freestanding PE32+
  guest (Clang/LLD, reproducible `--check`). It drives the real public
  surface: debug layer, device, command objects, an RTS0 root signature,
  a compute pipeline state (with damaged-bytecode rejection), committed
  resources on all three heap types, upload through `Map`, the exact
  barrier sequence, a one-group DXBC compute dispatch with root constants
  and direct root SRV/UAV descriptors, copy-back into a readback heap,
  queue signal plus `SetEventOnCompletion` waited through a real guest
  event, and exact verification of all four output words. Negative probes
  cover `Map` on `DEFAULT`, executing an open list, resetting a busy
  allocator and a graphics input layout that mismatches the shader
  signature. The witness then creates a graphics pipeline state from
  original vertex/pixel DXBC (assembled by the fixture generator),
  renders one constant-color triangle through the input assembler with
  a root-constant vertex transform, clears, copies the render target
  through `CopyTextureRegion` at pitch 256 and verifies exact pixels —
  the covered center carries the magenta vertex color while the corner
  keeps the opaque-black clear, and a pixel inside the untransformed
  triangle but outside the scale-0.5 result keeps the clear color,
  making the transform load-bearing. A second frame on the same render
  target with scale-1.0 constants flips that pixel to magenta through
  its own execute/fence/readback cycle, verifying per-frame constant
  animation. The witness passes on the x86-64 interpreter and the ARM64
  DBT at quanta 1 and 64 (two harness tests, green).
- A third frame proves D32 depth rasterization: a depth texture with a
  DSV-heap view, a depth-enabled pipeline state (LESS compare, writes
  on), a `COMMON -> DEPTH_WRITE` barrier, `ClearDepthStencilView` with
  the 1.0f clear passed by value in XMM3 per the Win64 ABI, then a near
  green triangle (z=0.3) drawn before a far red one (z=0.7) covering
  the same pixels. The center stays green (painter order alone would
  leave red), and the depth readback is pixel-exact: 0.3f at the
  covered center, 1.0f at the untouched corner. The pipeline validates
  the DSV format against the depth texture and requires the
  `DEPTH_WRITE` state for both clearing and drawing.
- A sixth frame proves scissor clipping: `RSSetScissorRects` bounds the
  rasterization to columns below 33, so the scale-1.0 triangle covers
  the center pixel while column 40 — inside the triangle but outside
  the scissor — stays clear.
- A seventh frame proves pixel-shader texture sampling: a 2x2 RGBA8
  texture (red/green top, blue/white bottom) uploads through a
  buffer-to-texture `CopyTextureRegion` footprint copy, transitions
  `COMMON -> COPY_DEST -> PIXEL_SHADER_RESOURCE`, and binds through two
  descriptor tables — one SRV range in a CBV/SRV/UAV heap, one sampler
  range in a sampler heap — set by `SetGraphicsRootDescriptorTable`.
  `CreateSampler` decodes the descriptor (point/linear filtering,
  wrap/clamp addressing; other modes refuse `E_NOTIMPL`) into sampler
  heap entries, and the draw validates the `PIXEL_SHADER_RESOURCE`
  barrier state before sampling. A full-screen triangle carrying uv in
  the color varying samples the texture point-filtered; all four
  quadrant pixels match exact texel colors on both CPU engines, and
  the same draw executes on the native Metal GPU validated against the
  CPU reference in the gpu-tests harness.
  A negative frame proves the validation is load-bearing: the same
  draw with the texture left in `COPY_DEST` fails
  `ExecuteCommandLists`.
  An eighth frame proves linear filtering: uv held constant exactly
  halfway between two row-zero texels whose channels are 254 and 0, so
  the bilinear blend must yield exactly 127 per channel — point
  sampling would produce one pure texel.
- A ninth frame proves instanced draws: the vertex shader declares
  `SV_InstanceID` through `dcl_input_siv` (system value 8 in v2),
  converts it with `utof` and shifts the triangle right by half the
  instance number. One `DrawInstanced(3,2,0,0)` produces both the
  base-position and the shifted copy — verified at columns inside each
  copy and outside both — while zero instances and nonzero start
  instances refuse `E_NOTIMPL`. The shared DXBC interpreter feeds the
  zero-based instance number through a widened per-lane input
  aperture, the generated MSL reads Metal's `[[instance_id]]` builtin,
  and the native validation harness executes the same instanced draw
  on the GPU with matching pixels.
- A fifth frame proves classic alpha blending: the blend-enabled
  pipeline state admits only the SRC_ALPHA/INV_SRC_ALPHA/ADD
  combination (others are rejected at creation time, negative-tested),
  and a half-alpha white triangle over the black clear produces exact
  128 grey, which only the correct blend equation yields.
- A fourth frame proves indexed draws: four corner vertices cover a
  full quad only through the six-entry R32 index buffer bound with
  `IASetIndexBuffer` — a linear readout of the same vertex buffer could
  not form even one triangle — with `INDEX_BUFFER` state membership
  validated as a bit (upload-heap `GENERIC_READ` includes it) and
  signed base-vertex shifting. Center, interior edge and exterior
  corner pixels are verified exactly.
- The witness caught real defects during development: three argument
  indexing bugs, the transition-barrier struct offsets, the
  root-descriptor aperture mapping, the `sret` hidden-pointer register
  order and the 32-bit width masking of narrow stack parameters
  (clang's narrow stores leave garbage in the upper slot halves), each
  fixed at the root.
- Four host-side integration tests drive the same dispatch end to end
  for the copy pipeline, allocator lifecycle and barrier-violation
  diagnostics.

The multiple-render-target frame draws one triangle through a dual-output
pixel shader into two targets in a single pass and checks both pixel-exactly:
slot zero observes the varying unchanged (magenta), slot one the permuted
varying (cyan). Execution validates each active target's barrier state,
shared extent and exact per-slot format agreement with the contiguous
`RTVFormats` array; per the documented semantics the pipeline's
`NumRenderTargets` decides how many outputs are written, extra bound targets
stay inactive and writes to unbound slots are discarded rather than rejected.
Mutation testing kills a revert of the descriptor-stride fix through this
frame: descriptor handles encode the slot index in 32-byte units of handle
space, so `GetDescriptorHandleIncrementSize` now reports 32 for every heap
type — previously RTV/DSV reported 8, which aliased every odd slot to index
zero and wrote both targets' outputs into the slot-zero resource.

## Native Metal execution

Every dispatch and draw also executes on the native Metal GPU when a
backend is installed, following the CPU-validated pattern of the d3d11
runtime: the CPU reference interpreter computes the expected results
first, the MSL generated by `compute_msl_bound`/`graphics_msl_bound`
runs through `xenora_metal::NativeCompute`, and the GPU output is
committed only when both agree — disagreement or a GPU-side failure
fails the command rather than trusting the hardware silently. The
service-agnostic translation closure is shared with the d3d11 runtime
(`d3d11_metal_backend::handler`). The `gpu-tests` witness run executes
all four engine/quantum configurations on real hardware with
`MTL_DEBUG_LAYER=1` and `MTL_SHADER_VALIDATION=1`: one compute dispatch
and seven draws per run reach the Metal device with zero validation
errors.

## DXGI swapchain presentation

The eleventh witness frame exercises the present cycle end to end: a
user32 window, `CreateDXGIFactory2`, and `CreateSwapChainForHwnd` with
the witness's d3d12 command queue — the DXGI service resolves the d3d12
queue object to its registered graphics queue cross-service. Both flip
back buffers are fetched through `GetBuffer` as surface-backed
`ID3D12Resource` objects whose canonical pixels live in the graphics
engine: render-target clears (and draws) redirect through the surface
frame writeback, and copies out of a back buffer read the canonical
frame in memory layout. `Present` publishes each buffer in sequence,
and the harness verifies exactly two presented frames with exact
per-pixel content — opaque red then opaque green across the full 64x64
extent — on both CPU engines at both scheduler quanta.

The bridge owns COM identity for back-buffer resources across repeated
`GetBuffer` calls. One root-cause defect surfaced during integration:
the non-reentrant DXGI service mutex self-deadlocked when the GetBuffer
dispatch re-acquired it through the bridge — the classification now
drops the guard before dispatching.

`CreateCommandList` now honors the BUNDLE command-list type and
`ExecuteBundle` replays bundle commands inline at the point of call, so
pipeline state inherits from the calling list and propagates back out
exactly as the documented inheritance rules require; indirect expansion
nests correctly inside bundle replay. Bundle legality is enforced at
record time — barriers, render-target binding, clears, copies, viewport
and scissor state and nested bundles are rejected, as Microsoft Learn
specifies. The witness records its verified indirect draw into a bundle
executed from the direct list, and both legality negatives are
mutation-tested as load-bearing.

`CreateCommandSignature` and `ExecuteIndirect` now replay indirect
draws and dispatches. Signatures are bounded to a single argument
descriptor of type DRAW, DRAW_INDEXED or DISPATCH with validated byte
stride; replay reads the argument records at execution time — copies
earlier in the same list are observed, exactly as the hardware contract
requires — expands them inline into the concrete commands and enforces
the documented INDIRECT_ARGUMENT state on the argument buffer plus the
count-buffer clamp and anti-DoS bounds. The witness drives its verified
triangle draw indirectly through a byte-identical argument record, and
the negative — a full pipeline whose argument buffer never entered
INDIRECT_ARGUMENT — is mutation-tested as load-bearing.

`CopyDescriptorsSimple` and a bounded `CopyDescriptors` now perform
real descriptor copies between same-type heaps — replacing what was a
silent no-op returning success. Ranges validate heap types and bounds,
overlapping copies within one heap observe pre-copy contents, and empty
source slots clear the destination, matching the raw-copy semantics
Microsoft Learn documents. The witness proves the path load-bearing:
every render-target clear flows through a copied descriptor, and
neutering the copy flips the witness to failure on both engines.

`Present` now validates the documented state machine for d3d12 chains:
the current back buffer must have transitioned back to the present
state, cross-checked against the live resource object the d3d12 service
tracks. `IDXGISwapChain3::GetCurrentBackBufferIndex` reports the
rotating flip index, and `ResizeBuffers` rejects the call while any
`GetBuffer` reference is still live — the witness proves both negatives
mutation-tested: neutering the present validation flips the witness to
failure, confirming the check is load-bearing rather than vacuous. The
resize rejection is enforced jointly with the graphics engine's surface
alias lifetime rules.

## Honest gaps (not implemented in this slice)

- Graphics is a bounded slice: one to four render targets (the
  multipass witness exercises two), depth is D32-float
  or depth24/stencil8 with stencil test/operations, indexed draws admit
  R16/R32 index buffers, blending limited to the classic
  SRC_ALPHA/INV_SRC_ALPHA/ADD combination, one scissor rectangle,
  pixel-shader textures bounded to tightly packed RGBA8 with point or
  linear filtering and wrap/clamp addressing, and `CopyTextureRegion`
  admits only full-resource copies. Swapchain presentation is
  bounded to flip-model RGBA8/BGRA8 swapchains on d3d12 direct queues
  with clear/draw content: copies into back buffers are rejected, the
  present-state and outstanding-reference validations run, and
  `IDXGISwapChain3` composition, positive-path resize and fullscreen
  transitions remain follow-up work.
- Static samplers are accepted but not yet bound.
These gaps are tracked in issue #2963 and define the follow-up slices.
