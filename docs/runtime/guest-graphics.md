# Guest graphics command path

Xenora's guest runtime can execute x86-64 programs, load original PE32+
executables, and translate gfx1030 vertex and pixel stages to Metal. What it
could not do, until this interface, was let a *guest program* author graphics
work. The D3D12-style runtime in `crates/loader/src/graphics.rs` offered
devices, command queues, allocators, command lists, resources, descriptor
heaps, root signatures, shader resource views, samplers, index buffers and
draws, but only as a Rust API that the guest could not reach.

The earlier prototype, `xenora_fixture.dll!SubmitGuestDraw`, did not close
that gap. It created its own device, queue, allocator and command list, read
one hardcoded 48-byte vertex buffer from a guest address, issued one
three-vertex draw with a caller-supplied clear colour, and returned a pixel
*count*. The guest could not create its own resources, bind its own index
buffer or render target, read a framebuffer back, or keep a device across
calls. A feature that exists inside the Metal backend but cannot be reached
from guest execution is not guest compatibility.

This document specifies the interface that closes it.

## Module and calling convention

The guest graphics path is exported from `xenora_graphics.dll`. It is a
separate module from `xenora_fixture.dll` so that the prototype services and
their existing fixtures keep working unchanged.

Every export uses the Win64 calling convention and returns an `HRESULT`
(`i32`) in `RAX`. `S_OK` is `0`. Failure codes are the usual Win32 values
mapped into `HRESULT` form, so `E_INVALIDARG` is `0x80070057` and `E_FAIL` is
`0x80004005`.

Guest object handles are opaque `u64` values. They are generation-checked, so a
handle of a destroyed object never resolves to a new object that reuses its
slot. Zero is not a valid handle. The guest passes a handle back exactly as it
received it; a handle is never a host pointer.

Creation exports that return an object handle require a non-null pointer to
eight writable guest bytes. They return `E_INVALIDARG` for an invalid output
before creating the object.

| Export | Arguments (Win64 order) | Effect |
| --- | --- | --- |
| `XenoraCreateDevice` | `ppDevice` | Creates a device and writes its handle to `*ppDevice`. |
| `XenoraCreateCommandQueue` | `device`, `listType`, `ppQueue` | Creates a command queue. `listType` must be `0` (direct). |
| `XenoraCreateFence` | `device`, `initialValue`, `ppFence` | Creates a device-owned timeline fence at a `u64` value and writes its handle to `*ppFence`. |
| `XenoraQueueSignal` | `queue`, `fence`, `value` | Signals the fence after earlier work and waits on that queue. |
| `XenoraQueueWait` | `queue`, `fence`, `value` | Records a dependency for the next execute or signal on the queue. |
| `XenoraGetFenceCompletedValue` | `fence`, `pValue` | Writes the completed `u64` value to eight writable guest bytes at `pValue`. |
| `XenoraDestroyFence` | `fence` | Destroys a fence once all applicable queue waits have been consumed. |
| `XenoraCreateCommandAllocator` | `device`, `listType`, `ppAllocator` | Creates a command allocator. `listType` must be `0`. |
| `XenoraCreateCommandList` | `device`, `allocator`, `listType`, `ppList` | Creates a recording command list. `listType` must be `0`. |
| `XenoraResetCommandList` | `list`, `allocator` | Resets a list onto an allocator of the same device and type, clears its commands and reopens recording. |
| `XenoraResetCommandAllocator` | `allocator` | Marks an allocator reusable once every list that uses it is closed and no failed submission is in flight. |
| `XenoraCreateBuffer` | `device`, `guestAddr`, `byteLength`, `ppResource` | Creates a buffer whose contents are the `byteLength` guest bytes at `guestAddr`. |
| `XenoraCreateRenderTarget` | `device`, `width`, `height`, `ppResource` | Creates an `R8G8B8A8_UNORM` two-dimensional render target. |
| `XenoraCreateTexture2D` | `device`, `width`, `height`, `format`, `guestAddr`, `ppResource` | Creates a single-level 2D texture from tightly packed `R8G8B8A8_UNORM` texels (28) or `BC1_UNORM` blocks (71) at `guestAddr`. `guestAddr` may be `0` for a texture with no guest backing. |
| `XenoraSetVertexBuffer` | `list`, `slot`, `resource`, `offset`, `stride` | Binds a vertex buffer at `slot`, which must be `0`. `stride` is the size of one vertex record in bytes and must be at least 16. |
| `XenoraSetIndexBuffer` | `list`, `resource`, `offset`, `dxgiFormat` | Binds an index buffer. `dxgiFormat` is `57` (`R16_UINT`) or `42` (`R32_UINT`). |
| `XenoraSetRenderTarget` | `list`, `resource`, `clearColor` | Binds the colour target and the clear colour. `resource` may be `0` for no target. `clearColor` is packed `R | G<<8 | B<<16 | A<<24`. |
| `XenoraSetViewport` | `list`, `width`, `height` | Sets the viewport. Both dimensions must be in `1..=4096`. |
| `XenoraDraw` | `list`, `vertexCount`, `instanceCount`, `startVertex` | Records a non-indexed draw. |
| `XenoraDrawIndexed` | `list`, `indexCount`, `instanceCount`, `startIndexBase` | Records an indexed draw. `startIndexBase` packs `startIndex` in the low 32 bits and a sign-extended 16-bit `baseVertex` in the high 32 bits. |
| `XenoraCloseCommandList` | `list` | Ends recording so the list can be executed. |
| `XenoraExecuteCommandLists` | `queue`, `list` | Executes a closed list. The rendered pixels are written into the bound render target. |
| `XenoraReadbackResource` | `resource`, `guestAddr`, `byteLength` | Copies exactly `byteLength` bytes from the start of a resource into guest memory at `guestAddr`. A zero length, a length beyond the resource, or an unwritable output span returns `E_INVALIDARG` without writing bytes. |
| `XenoraGetLastFrameInfo` | `ppInfo` | Writes four `u32`s: backend, width, height, draw count. |
| `XenoraCreateDescriptorHeap` | `device`, `heapType`, `numDescriptors`, `ppHeap` | Creates a descriptor heap. `heapType` is `0` (`CBV_SRV_UAV`) or `1` (`SAMPLER`). |
| `XenoraCopyDescriptors` | `dstHeap`, `dstSlot`, `srcHeap`, `srcSlot`, `count` | Copies `count` descriptors between heaps of the same type and device. Zero is a successful no-op; an out-of-range slot or mismatched heap returns `E_INVALIDARG` and writes nothing. |
| `XenoraCopyDescriptorsSimple` | `heap`, `dstSlot`, `srcSlot`, `count` | Copies `count` descriptors within one heap. Overlapping ranges are allowed and read the source snapshot. |
| `XenoraGetDescriptorHandleIncrementSize` | `heapType`, `pIncrement` | Writes the 32-byte increment for heap type `0` or `1` to four writable guest bytes. Other heap types return `E_INVALIDARG`. |
| `XenoraCreateShaderResourceView` | `device`, `heap`, `slot`, `resource`, `format` | Writes a shader resource view over `resource` into the heap slot. The format must equal the resource's. |
| `XenoraCreateSampler` | `device`, `heap`, `slot`, `filter`, `addressU`, `addressV`, `addressW` | Writes a sampler into the heap slot. The filter must be `0` (point). U and V each accept clamp (`1` or `3`), mirror (`2`), or mirror-once (`5`); W must be clamp. |
| `XenoraCreateSamplerFromDesc` | `device`, `heap`, `slot`, `guestDesc` | Reads one aligned 52-byte `D3D12_SAMPLER_DESC` from guest memory. Unlike the legacy call, U/V value `1` means wrap; border (`4`) uses the supplied colour. |
| `XenoraCreateRootSignature` | `device`, `srvParameter`, `samplerParameter`, `ppRootSignature` | Creates a root signature with exactly two pixel-stage descriptor tables: one for the shader resource view at root parameter index `srvParameter` and one for the sampler at `samplerParameter`. The two indices must differ. |
| `XenoraCreateRootSignatureRts0` | `device`, `payloadAddress`, `payloadBytes`, `ppRootSignature` | Creates a root signature by decoding a standalone RTS0 payload from guest memory. The payload address must be 4-byte aligned and the length must be a nonzero whole-DWORD length of at most 64 KiB. The runtime requires an unambiguous pixel-visible `t0` and `s0`. They may be named by descriptor tables, a root SRV descriptor, or a validated static sampler record; tables may use bounded multi-descriptor SRV or sampler ranges, explicit offsets or `APPEND`, and unused tables for other stages; every range must fit the 64-descriptor heap bound. Root CBV descriptors and root 32-bit constants are preserved for constant-buffer resolution. CBV/UAV ranges are bound as metadata and codec-valid range flags are preserved; malformed static sampler records, malformed range flags and non-admitted root flags are rejected rather than ignored. |
| `XenoraSetDescriptorHeaps` | `list`, `srvHeap`, `samplerHeap` | Binds at most one heap of each type. A heap of `0` means no heap of that type. |
| `XenoraSetGraphicsRootSignature` | `list`, `rootSignature` | Binds the root signature. |
| `XenoraSetGraphicsRootDescriptorTable` | `list`, `rootParameterIndex`, `heap`, `slot` | Binds the descriptor table for one root parameter. |
| `XenoraReserveGpuAddress` | `device`, `base`, `size` | Reserves a nonzero, 4-byte-aligned, non-overlapping guest GPU virtual address range. |
| `XenoraMapGpuAddress` | `device`, `base`, `size`, `resource`, `offset` | Maps a resource range into an exact reservation. The mapped range must stay inside the resource and `offset` must be 4-byte aligned. |
| `XenoraUnmapGpuAddress` | `device`, `base` | Removes the resource from a reservation without releasing the range. |
| `XenoraReleaseGpuAddress` | `device`, `base` | Releases an unmapped reservation. A mapped reservation returns `E_ACCESSDENIED`. |
| `XenoraTranslateGpuAddress` | `device`, `address`, `length`, `pResource`, `pOffset` | Translates a range inside one mapped reservation to a resource handle and byte offset. The whole range must stay inside the reservation. |
| `XenoraDestroyDescriptorHeap` | `heap` | Destroys a heap no live command list binds. Its slots are cleared, releasing the shader resource views that held textures. |
| `XenoraDestroyRootSignature` | `rootSignature` | Destroys a root signature no live command list binds. |
| `XenoraDestroyResource` | `resource` | Destroys a resource no live list, descriptor slot, mapping or in-flight submission references. |
| `XenoraDestroyCommandList` | `list` | Destroys a command list. |
| `XenoraDestroyCommandAllocator` | `allocator` | Destroys a command allocator. |
| `XenoraDestroyCommandQueue` | `queue` | Destroys a command queue. |
| `XenoraDestroyDevice` | `device` | Destroys a device. |

`XenoraGetLastFrameInfo` reports the backend that produced the last frame:
`0` for the deterministic software reference rasteriser and `1` for native
Metal. A guest that reports the wrong backend has not run on the GPU, and the
integration test checks this value rather than assuming it.

## Timeline fences

The queue and fence must belong to the same device. `XenoraQueueWait` records
the dependency and returns immediately. The next execute or signal applies it.
If its producer has yet to submit a sufficient signal, that operation returns
`HRESULT_FROM_WIN32(ERROR_TIMEOUT)` (`0x800705B4`). The queue retains the wait so
the guest can submit the producer signal and retry. Signals can repeat their
current value or increase it. Decreasing signals and `UINT64_MAX` are invalid.
The runtime allows 16 live fences and eight distinct pending fences per queue.

A native graphics context uses its configured Metal shared-event factory. The
software reference applies the same ordering with an in-memory timeline.
A device with a live fence, or a fence with a pending queue wait, cannot be
destroyed. Those refusals return `E_ACCESSDENIED`.

## Resource lifetime

Destruction is ordered, and the order is enforced rather than assumed. The
runtime distinguishes three kinds of reference: a recorded reference in a
recording or closed command list, a descriptor reference from a shader resource
view in a heap, and a mapping reference from a guest GPU virtual address range.
A resource may be destroyed only when all three are gone.

- A device cannot be destroyed while a queue, allocator, command list,
  resource, descriptor heap, root signature, fence or GPU address reservation
  created on it is still alive.
- A command allocator cannot be destroyed while a command list created from it
  is still alive. `XenoraResetCommandAllocator` refuses while any such list is
  recording or a failed submission has not been retired.
- A command list cannot be destroyed while it is still recording or while its
  failed submission awaits a reset. Close it first.
- A resource cannot be destroyed while any live command list, recording or
  closed, names it; while a descriptor heap slot views it; while it is mapped
  into a GPU address range; or while a failed submission still attributes it to
  a queue. Reset the list or destroy the heap to release those holds.
- A descriptor heap cannot be destroyed while a live command list binds it.
  Destroying the heap clears its slots, so the shader resource views stop
  holding their textures.
- A root signature cannot be destroyed while a live command list binds it.
- A command queue cannot be destroyed while a command list it submitted is
  still alive or a submission has not retired.

Each refusal is an explicit error, not a silent success and not a
use-after-free.

A failed submission is not retried implicitly. The synchronous executor
retires in-flight ownership only when `XenoraExecuteCommandLists` returns
success; after a validation or backend failure the list must be reset before it
can run again, and its resources stay in flight until then. This counter is not
a GPU-fence completion signal. Fence waits that fail before submission starts,
such as an unsatisfied `XenoraQueueWait`, remain retryable and do not poison the
list.

## Descriptor tables

Each shader-visible heap carries a monotonic revision that advances when a slot
is written or copied. A bound table records the revision it was recorded
against. At execution the draw reads the live slot, so a descriptor rewritten
or copied after recording is the one the draw observes; no host binding from an
earlier revision is reused. A zero-length copy succeeds without advancing the
revision.

`XenoraCopyDescriptors` requires heaps of the same type and device and a
destination and source range that fit. `XenoraCopyDescriptorsSimple` allows an
overlapping range because the source is snapshotted before the destination is
written.

## Guest GPU virtual addresses

The address model is caller-chosen and neutral. It makes no claim about the
Xbox GPU page-table layout, mapping granularity or physical placement. A
reservation is a nonzero, 4-byte-aligned range that does not overlap another
live reservation. Mapping requires an exact reservation and a 4-byte-aligned
resource offset. Translation returns a resource handle and byte offset and
never a host pointer. `XenoraTranslateGpuAddress` requires the whole requested
range to lie inside one mapped reservation.

## Vertex layout

A vertex record is `stride` bytes. A flat draw is a triangle list: it starts at
the start vertex, reads a `float4` position per vertex at the bound stride and
draws every complete triangle, so a flat guest may bind 16-byte records. A
textured draw reads a `float4` texture coordinate after each position and
therefore needs a stride of at least 32 bytes.

## Textured draws

A guest that wants a sampled texture binds it in the usual order:

1. Create the texture with `XenoraCreateTexture2D`, pointing at guest memory
   that holds its pixels.
2. Create a `CBV_SRV_UAV` descriptor heap and a `SAMPLER` descriptor heap.
3. Create a shader resource view over the texture in a slot of the first heap,
   and a sampler in a slot of the second.
4. Create a root signature whose descriptor tables can resolve the view at
   `t0` and the sampler at `s0`; the legacy positional helper creates exactly
   those two tables, while RTS0 may add bounded ranges and unused tables.
5. Record `XenoraSetDescriptorHeaps`, `XenoraSetGraphicsRootSignature` and one
   `XenoraSetGraphicsRootDescriptorTable` per root parameter, then the
   viewport, the render target, the vertex buffer and the draw.

The service computes the CPU and GPU descriptor handles for a heap slot
internally, so a guest never performs descriptor handle arithmetic and never
sees a host pointer. A slot beyond the heap's descriptor count is refused.

## The execution path

A guest draw now travels the whole way:

```
guest PE32+ executable
  -> loader maps, relocates, binds imports
  -> guest calls xenora_graphics.dll exports
  -> services drive the GraphicsContext
  -> graphics commands are recorded and validated
  -> the backend renders (software reference, or native Metal)
  -> Metal runs the translated gfx1030 vertex and pixel stages
  -> pixels are written into the bound render target resource
  -> XenoraReadbackResource copies them into guest memory
  -> the guest inspects them and exits with a status
```

The native path crosses the existing `BackendRenderer` closure boundary, so
`crates/loader` stays free of a direct Metal dependency and the software
reference rasteriser remains the default on hosts without a GPU.

## Limits

- No primitive restart. A flat draw is a triangle list with a discarded
  trailing partial triangle. Any positive instance count draws the image of
  one instance, and zero instances draw nothing. The guest service uses start
  instance zero. Textured non-indexed and indexed draws accept one
  instance of a triangle list, discarding a trailing partial triangle.
- Vertex records are a `float4` position, plus a `float4` texture coordinate
  for a textured draw.
- Render targets remain `R8G8B8A8_UNORM`. Sampled textures can also use `BC1_UNORM`, with both dimensions divisible by four. Both targets and textures are limited to 64 by 64 texels.
- The 2D point sampler supports clamp, mirror and mirror-once. Value `1` retains its legacy guest meaning of clamp, not wrap. The descriptor entry point additionally supports wrap and border on U/V; W remains clamp. It requires point filtering, zero bias and minimum LOD, finite nonnegative maximum LOD, anisotropy 1 and comparison NEVER. Border colours are transparent black, opaque black and opaque white.
- Descriptor heaps, shader resource views, samplers and root signatures are
  reachable. Root signatures can be built either through the legacy positional
  helper or a validated standalone RTS0 payload. The executable contract still
  samples only pixel-stage `t0` and `s0`, but RTS0 tables may contain bounded
  multi-descriptor SRV/sampler ranges, offsets and unused tables. Root
  constants, root CBVs, CBV/UAV ranges, upload or readback heaps, render
  target views and depth views are not reachable.
- Draw execution and readback are synchronous. Fences order work across guest
  queues.
- The `x86_64` guest architecture is decoded by Xenora; the guest is not an
  Xbox title and no console behaviour is established here.

## Reproducing

The original guest program is
[`tests/compat_fixtures/guest_graphics.c`](../../tests/compat_fixtures/guest_graphics.c).
Its build script is
[`tests/compat_fixtures/build-guest-graphics.sh`](../../tests/compat_fixtures/build-guest-graphics.sh),
which cross-compiles it to x86-64 PE32+ and checks that the tools it uses are
native ARM64. The integration test is
[`crates/loader/tests/guest_graphics_path.rs`](../../crates/loader/tests/guest_graphics_path.rs):

```sh
cargo test --locked -p xenora-loader --test guest_graphics_path -- --nocapture
```

The textured counterpart is
[`tests/compat_fixtures/guest_textured.c`](../../tests/compat_fixtures/guest_textured.c),
built by
[`tests/compat_fixtures/build-guest-textured.sh`](../../tests/compat_fixtures/build-guest-textured.sh)
and exercised by
[`crates/loader/tests/guest_textured_path.rs`](../../crates/loader/tests/guest_textured_path.rs):

```sh
cargo test --locked -p xenora-loader --test guest_textured_path -- --nocapture
```

`scripts/test-gpu.sh` runs the native Metal variants of the geometry and texture tests.

The two-queue fence workload is
[`fixtures/pe/guest-fence.c`](../../fixtures/pe/guest-fence.c). Rebuild or compare
the checked-in PE with `fixtures/pe/build-guest-fence.sh --check`. Run the software
reference test with `cargo test --locked -p xenora-loader --test guest_graphics_fences`.
Add `--features gpu-tests` for the native shared-event test on Apple Silicon.
