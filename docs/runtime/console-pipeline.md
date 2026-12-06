# Console shader containers and the Slot 86 pipeline frontend

This page describes how Xenora ingests the console shader containers it
observes on a pipeline-state stream and how a validated pipeline reaches the
native Metal renderer. It is a statement about Xenora's own bounded
implementation, not evidence about Xbox hardware.

## What is observed

The console device object has a `CreatePipelineState`-shaped slot at index 86.
Xenora has observed a call with `this` in `RCX`, a descriptor in `RDX`, an IID
in `R8` and the output pointer in `R9`. The descriptor is
`{ SIZE_T Size; const void *pPipelineStateSubobjectStream; }` and the observed
IID is the single, non-standard pipeline-state interface GUID the runtime uses
for both the older DXIL pipeline slot and this one.

The observed 688-byte stream matches the public D3D12 subobject layout: a root
signature, vertex, pixel, domain, hull and geometry shader slots, blend, sample
mask, rasterizer, depth-stencil, sample description, input layout, primitive
topology, render-target formats and depth-stencil format. The tail of the
stream contains console-specific words. The parser therefore validates the
public structure first and rejects any subobject it does not recognise instead
of treating unknown bytes as known state.

## Container ingestion

`crates/loader/src/cci.rs` reads one DXBC container, the public DXIL program
envelope and an authored console directory:

- **Public parts.** `DXBC` is checked for its total size, part directory,
  non-overlapping in-bounds parts and the `DXIL` part. `DXIL` checks its
  declared size, magic, version and program kind, and accepts either standard
  LLVM bitcode or the authored console directory.
- **Authored console records.** `XDAT`, `XBCH` and `FSSM` are **not**
  documented Xbox structures. Xenora defines one explicit interpretation of
  them so its own fixtures can exercise the complete path. The directory is
  bounded to 32 entries, every offset is four-byte aligned and in bounds,
  entries may not overlap, only a stored `XBCH` record is accepted, and a
  compressed flag is rejected with the flags in the diagnostic.
- **Native program.** A `NATV` entry wraps a `XBCH` record whose payload is an
  `XR2S` program. The program is checked for its own magic, version, stage and
  four-byte-aligned code length before its instruction span is returned.
- **Metadata.** An optional `FSSM` record carries the stage, architecture,
  user-SGPR count and `vertex_id`/`instance_id` flags. Only gfx1030
  (`0x0000_1030`) is accepted. If both stages carry metadata, their user-SGPR
  counts must agree.

A container that fails any of these checks is rejected with the failing record
and byte range. A structurally valid container that carries only metadata, or
bitcode that Xenora cannot translate, produces no native program and cannot
create a pipeline.

## Pipeline validation and the explicit ABI

`crates/loader/src/pipeline_stream.rs` walks the subobject stream, and
`crates/loader/src/graphics_pipeline.rs` converts it into an executable
description:

- Primitive topology must be triangle list, the sample count must be one, the
  sample mask must be full, there must be no depth attachment, at least one and
  at most four render targets must use `DXGI_FORMAT_R8G8B8A8_UNORM`, and blend
  and rasterizer state must match what the bounded renderer can execute.
- Each `D3D12_INPUT_ELEMENT_DESC` becomes a declared vertex attribute.
  Consecutive attributes fill consecutive VGPRs, and a vertex buffer's stride
  is the maximum declared end offset for its slot.
- User SGPRs become a single constant buffer and scalar constants. **Xenora
  does not invent Xbox root-constant or register assignments.** A shader that
  needs more inputs than the container states is rejected by the translator
  with the missing binding.

The derived `GraphicsAbi` is passed to
`xenora_shader::compile_graphics_with_abi`. The existing synthetic
`compile_graphics` entry point is unchanged and remains the default for the
older path.

## Native Metal execution

`NativeCompute::render_geometry_rgba8` compiles the translated MSL, creates a
real `MTLRenderPipelineState`, checks the pipeline reflection against the
caller's bindings, uploads each declared stream to a shared Metal buffer,
binds vertex buffers in the vertex stage and constant buffers in both stages,
and records a triangle-list draw. The target is a cleared `RGBA8Unorm` texture
whose contents are read back after the command buffer completes.

Before any GPU work, the loader checks that every declared vertex and constant
buffer is supplied exactly once, that the stream sizes match the ABI's stride
and element count, and that the vertex count is a non-zero multiple of three.
A second explicit-ABI draw in the same frame is refused because the backend
draw clears its whole image and cannot yet recover a coverage mask to compose
over an earlier draw.

## Tests

- `crates/loader/src/cci.rs` covers authored container round-trips, truncated
  directories, overlapping entries, unknown compression, stage mismatch and
  malformed metadata/programs.
- `crates/loader/src/pipeline_stream.rs` covers the observed 688-byte stream,
  duplicate and unknown subobjects, alignment/truncation, and the public blend
  and rasterizer layouts.
- `crates/loader/src/graphics_pipeline.rs` covers vertex-attribute derivation,
  per-instance elements and refused fixed-function state.
- `crates/loader/src/services/d3d12_device.rs` exercises Slot 86 directly: a
  stream without a native program, a missing translator, duplicate subobjects,
  a wrong IID, a null output and a successfully created executable pipeline.
- `crates/loader/tests/rdna2_abi_pipeline.rs` builds the authored container,
  derives its ABI, compiles the guest's gfx1030 instructions to MSL, draws the
  guest vertex buffer on Metal and asserts literal pixels from the readback.
  It skips only when the machine has no Metal device.

The end-to-end test proves that Xenora's ingestion, translation and renderer
agree with each other. Because the `XDAT`, `XBCH` and `FSSM` layouts are
Xenora's own definitions, it does **not** prove that a shipping title uses
those layouts or that Xenora can execute a commercial game.

## Current limits

- Only a stored `XBCH` record is implemented. Compressed records are refused.
- The console directory layout is an authored interpretation with evidence
  class U; a real title's directory must be identified before its containers
  are accepted.
- The explicit-ABI draw binds no textures and supports no depth, blending,
  multisampling, index buffers or indirect arguments.
- Render pipeline objects are not cached.
- `XENORA_SLOT86_TRACE=1` prints the descriptor, stream, container, metadata,
  pipeline-state and creation decisions. It is a diagnostic aid, not a claim
  of compatibility.
