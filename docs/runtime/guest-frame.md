# Guest frame pipeline

The [guest graphics command path](guest-graphics.md) draws fixed triangles into
a 64 by 64 target. The frame pipeline is a second, richer path in the same
`xenora_graphics.dll`: a guest creates upload, default and readback buffers,
render-target textures, constant buffer and render target views, pipeline states
and command lists, then renders and reads the result back.

It is a **synthetic** interface. Its names, heap types, resource states and
structures follow Direct3D 12, but the ABI is Xenora's own and the shaders are
fixed programs authored for Xenora. It runs no console shader and establishes
nothing about Xbox hardware. The translated gfx1030 graphics stages do not read
constant buffers yet, so guest-supplied shader code cannot use this path.

Devices, command queues and fences are the objects of the command path: a guest
creates them with the existing `XenoraCreateDevice`, `XenoraCreateCommandQueue`
and `XenoraCreateFence`. Everything else is created by the `XenoraFrame*`
exports below. Frame objects and command-path objects share one handle space
but are not interchangeable.

## Calls

Every export uses the Win64 calling convention and returns an `HRESULT`:
`S_OK`, `E_INVALIDARG` for a bad handle, argument, range or state,
`E_ACCESSDENIED` for an object still in use, `E_OUTOFMEMORY` for an exhausted
count or byte budget, `ERROR_TIMEOUT` for an unsatisfied queue wait, and
`E_FAIL` for a backend failure. A bad argument never faults the guest. Handles
are passed by value. Structures are little-endian and 4-byte aligned. A
creation export writes the new handle to its last argument and creates nothing
if that pointer is not writable.

| Export | Arguments | Effect |
| --- | --- | --- |
| `XenoraFrameCreateBuffer` | `device`, `heapType`, `size`, `ppResource` | A zeroed buffer in a `DEFAULT` (1), `UPLOAD` (2) or `READBACK` (3) heap. |
| `XenoraFrameCreateTexture2D` | `device`, `pDesc`, `ppResource` | A default-heap texture of zero texels. `pDesc` is `{u32 width, u32 height, u32 mipLevels, u32 format, u32 flags, u32 initialState}`; `mipLevels` is 1 up to the full chain. Colour formats are `R8G8B8A8_UNORM` (28), `B8G8R8A8_UNORM` (87) and `R16G16B16A16_FLOAT` (10); depth formats are `D32_FLOAT` (40) and `D24_UNORM_S8_UINT` (45). The flags are `ALLOW_RENDER_TARGET` (1), for colour formats, and `ALLOW_DEPTH_STENCIL` (2), which depth formats require; depth textures have one level. |
| `XenoraFrameMap` | `resource`, `ppData` | Writes the guest address of an upload or readback buffer. |
| `XenoraFrameUnmap` | `resource` | Balances one map. |
| `XenoraFrameDestroyResource` | `resource` | Releases a resource and its mapped pages. |
| `XenoraFrameGetMemoryInfo` | `pInfo` | Eight `u64`: upload, readback, default-buffer and texture bytes, their peak sum, the byte budget, live resources, refused creations. |
| `XenoraFrameGetInfo` | `pInfo` | Eight `u64`: backend (0 reference, 1 Metal), executed lists, render passes, draws, bytes uploaded, bytes read back, pipeline cache hits and misses. |
| `XenoraFrameCreateDescriptorHeap` | `device`, `type`, `count`, `ppHeap` | A heap of `CBV_SRV_UAV` (0), `SAMPLER` (1), `RTV` (2) or `DSV` (3) descriptors, 1 to 256. |
| `XenoraFrameDestroyDescriptorHeap` | `heap` | Releases a heap. |
| `XenoraFrameCreateConstantBufferView` | `heap`, `slot`, `resource`, `offset`, `size` | A view of 256 to 4096 bytes of an upload or default buffer. Offset and size are multiples of 256. |
| `XenoraFrameCreateRenderTargetView` | `heap`, `slot`, `resource` | A view of level 0 of a render-target texture. |
| `XenoraFrameCreateDepthStencilView` | `heap`, `slot`, `resource` | A view of a depth-stencil texture. |
| `XenoraFrameCreateShaderResourceView` | `heap`, `slot`, `resource`, `pDesc` | A view of a texture's mips. `pDesc` is `{u32 format, u32 mostDetailedMip, u32 mipLevels}`; the format is the texture's, or `R32_FLOAT` (41) for a `D32_FLOAT` depth texture, and `mipLevels` `0xffffffff` takes every remaining level. |
| `XenoraFrameCreateSampler` | `heap`, `slot`, `pDesc` | A sampler from a 52-byte `D3D12_SAMPLER_DESC`. |
| `XenoraFrameCreatePipelineState` | `device`, `pDesc`, `ppState` | `pDesc` is ten `u32`: program, render-target format (0 for depth only), depth-stencil format (0 for none), depth enable, depth write, `D3D12_COMPARISON_FUNC`, `D3D12_CULL_MODE` (0 is none), front counter-clockwise, stencil mode (0 disabled, 1 replace on pass, 2 test equal) and zero. Without a depth format the depth fields are zero. |
| `XenoraFrameDestroyPipelineState` | `state` | Releases a pipeline state. |
| `XenoraFrameCreateCommandList` | `device`, `ppList` | A direct command list, open for recording. |
| `XenoraFrameCloseCommandList` | `list` | Ends recording. |
| `XenoraFrameResetCommandList` | `list` | Empties a closed list and records again. |
| `XenoraFrameDestroyCommandList` | `list` | Releases a closed list. |
| `XenoraFrameResourceBarrier` | `list`, `resource`, `before`, `after` | One state transition of a default-heap resource. |
| `XenoraFrameCopyBufferRegion` | `list`, `dst`, `dstOffset`, `src`, `srcOffset`, `size` | Copies between buffers. Upload buffers are only sources, readback buffers only destinations. |
| `XenoraFrameCopyBufferToTexture` | `list`, `pFootprint` | Copies a whole mip level from a buffer. |
| `XenoraFrameCopyBufferToTextureRegion` | `list`, `pFootprint`, `pRegion` | Copies a rectangle of a mip level; `pRegion` is `{u32 x, u32 y, u32 width, u32 height}` and the footprint holds that rectangle. |
| `XenoraFrameCopyTextureToBuffer` | `list`, `pFootprint` | Copies a whole mip level into a readback buffer. |
| `XenoraFrameSetRenderTargets` | `list`, `rtvHeap`, `rtvSlot`, `dsvHeap`, `dsvSlot` | Binds the targets; a zero heap binds none of that kind, and at least one is given. |
| `XenoraFrameClearRenderTargetView` | `list`, `rtvHeap`, `rtvSlot`, `pColor` | Fills a target with four floats. |
| `XenoraFrameClearDepthStencilView` | `list`, `dsvHeap`, `dsvSlot`, `flags`, `depthBits`, `stencil` | Clears depth (flag 1) to the float with bits `depthBits`, and stencil (flag 2). |
| `XenoraFrameSetStencilRef` | `list`, `reference` | The stencil reference, 0 to 255. |
| `XenoraFrameSetViewport` | `list`, `pViewport` | Six floats as in `D3D12_VIEWPORT`. |
| `XenoraFrameSetScissorRect` | `list`, `pRect` | Four `i32` as in `D3D12_RECT`. |
| `XenoraFrameSetPipelineState` | `list`, `state` | Binds the pipeline state. |
| `XenoraFrameSetDescriptorHeaps` | `list`, `viewHeap`, `samplerHeap` | Binds the `CBV_SRV_UAV` heap and, unless zero, the sampler heap. |
| `XenoraFrameSetGraphicsConstantBuffer` | `list`, `parameter`, `slot` | Root parameter 0 is vertex `b0`, 1 is pixel `b1`; the slot is of the bound heap. |
| `XenoraFrameSetGraphicsShaderResource` | `list`, `register`, `slot` | Binds pixel texture `t0` or `t1` to a view of the bound heap. |
| `XenoraFrameSetGraphicsSampler` | `list`, `register`, `slot` | Binds pixel sampler `s0` to a sampler of the bound sampler heap. |
| `XenoraFrameSetVertexBuffer` | `list`, `inputSlot`, `resource`, `offset`, `size`, `stride` | Input slot 0 holds vertices and slot 1 instance records. The stride is 32 to 2048 and a multiple of 4. |
| `XenoraFrameSetIndexBuffer` | `list`, `resource`, `offset`, `size`, `format` | `R16_UINT` (57) or `R32_UINT` (42). |
| `XenoraFrameDrawInstanced` | `list`, `vertexCount`, `instanceCount`, `startVertex`, `startInstance` | A triangle list of up to 4096 instances. |
| `XenoraFrameDrawIndexedInstanced` | `list`, `indexCount`, `instanceCount`, `startIndex`, `baseVertex`, `startInstance` | An indexed triangle list, instanced the same way. |
| `XenoraFrameExecute` | `queue`, `list` | Executes a closed list and writes the readback buffers before returning. |

A footprint is `{u64 buffer, u64 offset, u32 rowPitch, u32 mipLevel, u64 texture}`.
The offset is a multiple of 512 and the row pitch a multiple of 256, as for
Direct3D 12 placed footprints; the last row needs only its texels.

## Programs

A vertex is a record of two `float4`: position and attribute. An instance
record, from the stream at input slot 1, is a `float4` offset (`xyz`) and scale
(`w`) followed by a `float4` tint; without a stream the offset is zero, the scale
and tint one. `SV_InstanceID` counts from zero in every draw, while the record
fetched is `startInstance` plus it, as in Direct3D.

The vertex constants (`b0`) hold four matrix rows at byte 0, a `float4`
instance step at byte 64 and four rows of a light matrix at byte 80. With vertex
position `p`, record `r` and instance identifier `i`, the local position is
`(p.xyz * r.w + r.xyz + i * step.xyz, p.w)`; the clip and light positions are
the dot products of the matrix rows with it. The pixel constants (`b1`) hold a
`float4` tint at byte 0 and a `float4` of sampling parameters at byte 16. Every
program multiplies its colour by the instance tint and the pixel tint.

| Program | Pixel |
| --- | --- |
| 0, colour | The perspective-correct attribute. With no render target it renders depth only. |
| 1, textured | `t0` sampled with `s0` at the attribute's `xy`. A non-negative sampling `x` is an explicit level of detail (`SampleLevel`); a negative one selects the implicit level from screen-space derivatives (`Sample`). |
| 2, shadowed | As textured, then, if the light position divided by its `w` is inside the light's view and the depth texel of `t1` there is less than its depth minus sampling `y`, the colour is multiplied by sampling `z`. |

## Depth, stencil and formats

The pipeline's formats must be the bound targets'. The depth test compares the
screen-linear depth with the `D3D12_COMPARISON_FUNC`; the stencil modes are a
subset of Direct3D 12 stencil state. A draw that writes depth or stencil needs
`DEPTH_WRITE`; a read-only test also accepts `DEPTH_READ`. Culling follows
Direct3D's screen winding, clockwise front unless the pipeline says otherwise.

Apple GPUs have no 24-bit depth format, so both backends keep `D24_UNORM_S8_UINT`
depth as 32-bit float: depth comparisons are more precise than on a 24-bit
buffer, and the 24-bit value is produced only when the texture is read back, as
one `u32` with the stencil in the top byte. A `D32_FLOAT` readback is one float
per texel.

## Textures and samplers

A texture is a mip chain; each level halves the previous one, rounding down, to
at least one texel. Levels are filled by copies from buffers, either whole or a
rectangle at a time, so a guest can update a mapped texture incrementally. A
shader resource view's level 0 is its most detailed mip, and it needs the
texture in `PIXEL_SHADER_RESOURCE`.

A sampler takes point or linear minification, magnification and mip filters
(`D3D12_FILTER` bits 0, 2 and 4), the address modes wrap, mirror, clamp, border
and mirror once on U and V, a level-of-detail range, and the border colours
transparent black, opaque black or opaque white when an axis reads the border.
Anisotropy, comparison, reduction filters, LOD bias and other border colours are
refused. The software reference keeps eight fractional bits of linear and mip
weights, the minimum Direct3D requires; native results for filtered samples may
differ from it by one step of 1/255.

## Heaps and memory

Upload and readback buffers are guest pages: `XenoraFrameMap` returns their
address, which stays valid until the buffer is destroyed. The guest writes an
upload buffer and the list reads it when it executes; each range a draw uses is
copied once into the submission. Default-heap buffers are written only by
copies. Texture contents live in the backend, in private storage on Metal, and
reach the guest only through a copy to a readback buffer. The pipeline does not
alias guest pages as Metal buffers, because guest memory is not page-backed host
memory; each transfer direction costs one copy.

A context holds at most 256 resources and 128 MiB, a buffer at most 16 MiB, and
mapped buffers share a 64 MiB guest allocation budget. Targets are at most 1920
by 1080 and textures 2048 by 2048. A list records at most 4096 commands and a
draw assembles at most 262,144 vertices.

## States and lifetimes

Upload buffers are always in `GENERIC_READ` and readback buffers in
`COPY_DEST`. Default-heap resources start in `COMMON` (textures in the state
their description names) and change only through barriers whose `before` state
matches. There is no implicit promotion: a vertex or constant buffer must be in
`VERTEX_AND_CONSTANT_BUFFER`, an index buffer in `INDEX_BUFFER`, a copy source
in `COPY_SOURCE`, a copy destination in `COPY_DEST` and a target in
`RENDER_TARGET`.

Execution first plans the whole list. If any command is invalid in the state it
would meet, the call fails and nothing changes: no state, buffer, texture or
guest byte. A backend failure after planning is reported and may leave textures
partly written.

Render target views are read when `XenoraFrameSetRenderTargets` is recorded;
constant buffer views are read when the list executes, as descriptor tables are
in Direct3D 12. A resource, heap or pipeline state that a recording list names
cannot be destroyed. A view of a destroyed resource is stale and fails the list
that uses it. A device cannot be destroyed while any frame object of it exists.

## Backends

Lists execute on the software reference of `xenora-frame` unless a native
backend is installed. The CLI installs `xenora-metal`'s `MetalFrameBackend`
when it selects Metal; a context configured for Metal without a native frame
backend refuses frame work rather than falling back.

## Reproducing

```sh
cargo test --locked -p xenora-frame
cargo test --locked -p xenora-loader --lib frame
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 cargo test --locked -p xenora-metal --features gpu-tests --test frame -- --test-threads=1
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 cargo test --locked -p xenora-loader --features gpu-tests --test frame_metal
```

The Metal tests require interpolated channels to be within one step of 1/255 of
the software reference; flat colours and coverage must match exactly.
