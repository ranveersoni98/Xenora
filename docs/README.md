# Xenora documentation

## Getting started

Start with the [project README](../README.md) for scope and build commands,
then read the [interface contracts](interfaces.md). Run the
[independent validation suite](../tests/validation/README.md) before changing
either path. The [changelog](../CHANGELOG.md) records notable changes. The
retired prototype's fixture and coverage record is in
[X1 retirement](testing/x1-retirement.md).

## Architecture and technical design

- [Interface contracts](interfaces.md) — Translated shader stages, guest services, native command submission, and synthetic textures.
- [Fixture memory model](adr/0003-demo-memory-model.md), [shared MUBUF output memory](adr/0005-mubuf-shared-output-memory.md), [bounded FLAT/GLOBAL memory](adr/0006-flat-virtual-address-space.md) and [CPU boundary](adr/0004-cpu-boundary.md) — Buffer bindings, bounded multi-word access, atomics, guest address translation, and dependency direction.

## Native Metal graphics

- [Translated offscreen stages](interfaces.md#translated-offscreen-stages) — Translated vertex and pixel stages for the bounded gfx1030 subset.
- [Blend and depth passes](interfaces.md) — Native blend and depth graphics passes with per-draw state.
- [Bounded GPU workload resource budget](interfaces.md#bounded-gpu-workload-resource-budget) — Current guest, submission, compilation and staging caps, their rejection behavior and the unimplemented indirect-work rule.
- [Apple GPU evidence](research/apple-gpu.md) and [host lab record](research/host-lab.md) — Observed behavior and historical floating-point results.
- [Metal acceleration-structure boundaries](research/metal-acceleration-structures.md) — Public build/refit/copy lifetime, scratch ownership, synchronization and deterministic fixture requirements.

## RDNA 2 decoding and shader translation

- [Horizontal image experiments](testing/horizontal-image-experiments.md) — Offline exact-byte plans and readback classification for five unresolved forms.
- [Fork graphics and shader checkpoint](research/fork-graphics-shaders-2026-12-01.md) — Contribution summary, evidence boundaries and proposed integration order; these are fork results, not upstream coverage.

- [Instruction coverage](shaders/instruction-coverage.md) — Desktop gfx1030 instruction forms, operand limits, and CPU and GPU results.
- [Semantic coverage](shaders/semantic-coverage.md) — Generated per-family counts of identified, declared, decoded, lowered and verified gfx1030 forms.
- [gfx1030 semantic campaign](coordination/rdna2-campaign.md) — P0 family backlog, ownership, and verification checkpoints.
- [MIMG explicit-LOD 2D sampling](shaders/mimg.md) — `IMAGE_SAMPLE_LZ`, `IMAGE_SAMPLE_L` and bounded typed `IMAGE_LOAD`/`IMAGE_LOAD_MIP`, their T#/S# contract, refusals and Metal binding.
- [RDNA 2 execution-semantics preparation](shaders/rdna2-preparation.md) — Research-only vectors, contracts and syntax fixtures for packed dot products, EXEC-writing compares, FMA, image loads, DS, multi-word MUBUF, loops and DPP.
- [Indexed buffer memory and atomics](shaders/buffer-memory.md) — Multi-word MUBUF accesses, disjoint output memory, atomic wait rules and the Metal mapping.
- [SOP1 EXEC-writing forms](shaders/sop1-saveexec.md) — The twelve Wave32 forms that read, combine and rewrite the execution mask.
- [SOP2 scalar ALU](shaders/scalar-alu.md) — Supported scalar add, subtract and bitwise forms, their SCC rules and sources.
- [Semantic registry](shaders/semantic-registry.md) — How to add an instruction form: registry fields, validation, generation and the independence rule.
- [Scalar buffer loads](shaders/scalar-memory.md) — SMEM loads, their bounds and wait rules, and where a loaded SGPR may be used.
- [Local Data Share](shaders/data-share.md) — Bounded per-wave LDS, DS reads/writes/atomics, wait rules and the threadgroup memory contract.
- [Run-time EXEC divergence](shaders/exec-divergence.md) — Wave32 mask composition, predicated integer writes, structured branches and bounded loops.
- [Run-time uniform branches](shaders/runtime-branches.md) — `s_cbranch_scc0` on a loaded value, if/else regions and their limits.
- [VOP1 vector unary and swap](shaders/vector-unary.md) — Wave32 integer bit operations, register exchange, and operand limits.
- [VOP3P packed 16-bit integer arithmetic](shaders/packed-math.md) — The fourteen packed signed and unsigned add, subtract, min, max, multiply-add and shift forms, their element-wise encoding and their wrapping results.
- [Half-precision conversions](shaders/half-precision.md) — The six VOP1 binary16/binary32 and integer/binary16 conversions, their exact integer kernels, pinned modes and domain.
- [Binary32 and integer conversions](shaders/float-integer-conversions.md) — The truncating binary32-to-integer forms and the exact 4-bit offset table.
- [Binary16 rounding and packed saturation](shaders/half-rounding-and-packing.md) — The four integral-rounding forms and the packed 16-to-8-bit saturation.
- [Binary32 fract and frexp](shaders/f32-fract-frexp.md) — The fractional part, binary significant and free exponent for binary32.

- [Wave32 binary32 vector arithmetic](shaders/vector-binary-f32.md) — VOP2 arithmetic, DX9 legacy multiply and VOP3 MED3, with their NaN, signed-zero and operand-modifier rules.
- [VOP2 select and carry](shaders/vector-vcc.md) — Wave32 lane selection, carry and borrow through the vector condition code.
- [VOPC integer compares](shaders/vector-compare.md) — Wave32 compare forms, the VCC/EXEC contract, runtime `s_cbranch_vccz` and the Metal mapping.
- [Metal Shading Language generation](shaders/msl.md) and [independent CPU reference](shaders/reference-interpreter.md) — Translation rules and separate CPU execution models.

## Guest CPU and runtime experiments

- [X1 prototype retirement](testing/x1-retirement.md) — Historical coverage map and byte-built fixtures from the retired standalone experiment workspace.
- [x86-64 instruction registry](cpu/instruction-registry.md) — Shared decoder, generated tables, semantics, native lowering and how to add a verified instruction form.
- [Static CPU-coverage triage](diagnostics/import-audit/cpu-coverage.md) — Reproduce the frozen PE-byte blocker summary, distinguish first-in-traversal from lowest RVA, and hand observed groups to the right owners.
- [Runtime service registry](runtime/registry.md), [typed service coverage](runtime/services.md) and the [live inventory](runtime/inventory.md) — Import resolution, typed Win64 adapters, manual registrations, aliases and status metadata.
- [DbgHelp PDB symbol and line resolution](runtime/dbghelp-pdb.md): MSF 7.0 databases authenticate guest symbols and source lines.
- [Historical runtime recovery manifest](runtime/recovery-manifest.md) — File-by-file recovery status and remaining review boundaries.
- [Guest DbgHelp diagnostics](runtime/dbghelp.md) — PE export symbols, AMD64 stack unwinding and bounded guest-only MDMP files.
- [PE32+ resource inspection](runtime/pe-resources.md) — Checked executable and DLL resource directory indexing, string and version data, identity-only manifests and original fixture readback.
- [Static import audit](diagnostics/import-audit/README.md), [gap triage](diagnostics/import-audit/gap-triage.md) and [frozen gap classification](diagnostics/import-audit/frozen-gap-classification.md) — Interpretation of the ignored PE-byte census, its evidence boundary, artifact validation, non-runtime follow-up triage and the current disposition of the frozen unresolved import set.
- [XTRE startup slice](runtime/xtre.md) — Validated application configuration, isolated sessions, scoped synthetic storage, opt-in reference or native Metal graphics startup, bounded persistent authored sessions, ordered milestones, first-failure diagnostics and the original executable acceptance fixtures.
- [Package entry observation](runtime/package-entry-observer.md) — Root executable entry boundaries and the initial guest thread environment block.
- [COM base services](runtime/com.md) — Partial apartment, GUID, task allocation and class lookup behavior, with explicit object-model limits.
- [Local TLS, certificates and Schannel SSPI](runtime/tls-x509-sspi.md) — Explicit session trust, X.509 chains, signed messages, Authenticode and memory-loopback TLS 1.2.
- [Guest WinRT system classes](runtime/winrt-system.md) — Foundation, observable collections, storage, streams, JSON, URI and Gamepad.
- [Windows platform infrastructure](runtime/windows-platform-infrastructure.md) — HSTRING, bounded COM objects, WinRT activation/errors, CNG hashing, loopback networking, ETW registration and OLE Automation ownership limits.
- [OLE Automation safe arrays](runtime/oleaut32-safearray.md) — Owned `SAFEARRAY` descriptors on the private OLE heap, the Win64 layout and documented dimension order, deep `BSTR` and `VARIANT` element ownership, lock, copy and redimension rules, `VT_ARRAY` variant handling, and the element types and limits Xenora refuses.
- [Guest property store and PROPVARIANT helpers](runtime/propsys.md) — The `propsys.dll` property key text, the in-memory property store and its four COM interfaces, a bounded serialized property storage buffer, `PropVariantCopy`, `PropVariantClear` for `BSTR` and vectors, conversion and comparison, and the `VARIANT` bridge, with Xenora's own policy choices and the forms that stop the guest.
- [Guest threads](runtime/threads.md) — Deterministic scheduler, thread services, limits and tests.
- [Guest process sessions and named IPC](runtime/session-ipc.md) — Session namespaces, shared sections, named waitable objects, job limits, pipe endpoint lifetime and deterministic child scheduling.
- [Guest GDI32 device contexts and USER32 painting](runtime/gdi32.md) — Device contexts, bitmap transfers, regions, paths, text and window invalidation.
- [USER32 windows and posted messages](runtime/thread-messages.md) — Headless guest windows, procedure callbacks, per-thread queues and lifecycle limits.
- [DXBC shader bytecode and D3DCompiler](runtime/dxbc-sm5.md) — Bounded SM4/5 decoding, SM5 CPU and Metal execution, and guest shader reflection.
- [Public DXIL Shader Model 6](shaders/dxil-sm6.md) — LLVM bitstream decoding, typed SSA validation, bounded CPU and native Metal profiles.
- [Guest Direct3D 11 and DXBC execution](runtime/d3d11-dxbc.md) — Device and context COM interfaces, resources, bound SM5 execution on CPU and Metal, and DXGI presentation.
- [Guest graphics command path](runtime/guest-graphics.md) — The guest-callable graphics ABI, translated instancing and mip sampling, indexed indirect commands, attachment readback and ordered resource destruction.
- [Guest Direct2D and DirectWrite](runtime/d2d-dwrite.md) — The partial public Direct2D/DirectWrite COM interfaces, the clean-room OpenType parser and vector rasterizer, the synthetic font, DXGI surface interop and the presented-frame witness.
- [X3DAudio spatialization, IMA-ADPCM and XAPOFX](runtime/x3daudio-dsp.md) — The bounded x3daudio1_7.dll spatial math, the IMA-ADPCM codec and the FXEQ/FXEcho/FXMasteringLimiter effects behind xapofx1_5.dll!CreateFX.
- [Guest Windows Imaging Component (WIC)](runtime/wincodec.md) — CPU PNG, JPEG, BMP and DDS decoding, guest COM pixel conversion, scaling and bitmap lock contracts.
- [Guest DXGI swapchains](runtime/dxgi-swapchain.md) — The partial public DXGI COM interfaces, headless window swapchains, resource lifetimes, latency credits and explicit reference/Metal presentation.
- [Guest frame pipeline](runtime/guest-frame.md) — A synthetic Direct3D 12-shaped ABI with upload, default and readback heaps, constant buffer views and command lists, on the software reference and native Metal.
- [Guest compute dispatch](runtime/guest-compute.md) — Synthetic Win64 compute pipelines, nine word-buffer views, three-dimensional threadgroups, LDS, barriers, integer atomics and CPU/Metal readback.
- [Guest triangle ray tracing](runtime/guest-raytracing.md) — A synthetic Win64 ABI for persistent triangle/instance structures and batched primary and shadow rays through the software BVH and native Metal backends.
- [Live guest presentation](runtime/live-guest-presentation.md) — The `XPF1` Rust-to-Swift frame transport, pending-frame pacing, Metal surface and its three-texture upload ring, display latency, input forwarding, statistics and honest limits of showing an authored guest's frames as it renders them.
- [MetalFX upscaling in the Guest Presentation window](app/metalfx-presentation.md) — Capability detection, the scaling decision and its visible fallbacks, scaler reuse, quality presets, versioned graphics settings, tests and preliminary GPU timings.
- [MetalFX temporal upscaling](app/metalfx-temporal.md) — The versioned temporal input contract, history resets, the authored scene with real depth and motion vectors, and measured reconstruction results.
- [MetalFX frame interpolation](app/frame-interpolation.md) — Generated frames between rendered frames in the fixture window, frame pacing, separate rendered, generated and presented counts, measured results, and why the MetalFX denoiser is not used.
- [Xenora.app architecture](app/architecture.md) — Who owns the macOS app's state, where the app meets the Rust runtime and its helper processes, main-thread costs found in an audit, and why building the app needs Xcode.
- [Performance telemetry](app/performance.md) — Measured session metrics, bounded history, export and Instruments signposts.
- [Packaged scene fixture](../fixtures/pe/package-scene/README.md) — Relocate a guest DLL, render two reference frames and export the guest file through the CLI.
- [GDeflate tiled streams](runtime/gdeflate.md) — Bounded clean-room tiled-stream decoding, validation limits, vector provenance and non-goals.
- [Guest audio runtime](runtime/xaudio2.md) — XAudio2 voices and deferred commands, PCM and ADPCM decoding, audio routing, guest callback scheduling, the native CoreAudio sink and the WASAPI render, loopback, synthetic capture and stream clock boundary.
- [cabinet.dll compression](runtime/cabinet-compress.md) — Compression API services, MSZIP/XPRESS/XPRESS_HUFF/LZMS bounds, FDI extraction and provenance.
- [DirectStorage-style host streaming](runtime/directstorage.md) — Bounded host queues, a guest `dstorage.dll` memory-destination COM adapter, status/fence/event markers, cancellation, memory reads, LZ4 frame decompression and a bounded native Metal batch path, with explicit ABI exclusions.
- [Host save containers](runtime/save.md) — Bounded local provider/container/blob persistence with atomic multi-blob updates, quotas, corruption detection, session-scoped namespaces and explicit cloud and guest-ABI limits.
- [Deterministic local user profiles](runtime/profiles.md) — Host-only local profile fixtures, session-local IDs, gamertag components, handle lifecycle, persistent guest-profile settings and explicit Xbox Live/network limits.
- [Read-only package VFS](runtime/package-vfs.md) — Bounded multi-drive host package mounts, case-insensitive Windows-style path resolution, traversal refusal, concurrent read-only handles, an isolated writable user overlay with whiteout deletes, and the opt-in guest package drive `P:`.
- [Guest CPU research](research/cpu-boundary.md) — Public specifications and unresolved console requirements.
- [Win64 process environment and native runtime ABI](runtime/peb-ntdll-abi.md) — Guest PEB/TEB records, linked loader lists, normalized process parameters, native queries and loader/string services.
- [Runtime DLL process shutdown fixture](../fixtures/pe/runtime-process-detach/README.md) — Ordered termination notifications, shared and pinned dependencies, worker initiation and abrupt self-termination.
- [Integrated PE loader fixture](../fixtures/pe/integrated-loader/README.md) — Original C++ executable and DLLs exercising delay imports, static TLS, worker notifications, resource views, repeated loads and process shutdown on both CPU engines.
- [Synthetic import fixtures](../tests/compat_fixtures/README.md) — Reproducible PE32+ builds and expected service behavior.

## Native media and middleware

- [Middleware compatibility coverage](middleware/coverage.md) — Implemented, partial, unsupported and research-only networking, upscaling, acceleration-structure and media surfaces.
- [Native video playback foundation](video-playback.md) — AVFoundation-backed lifecycle, frame timing, seeking, ownership and explicit codec/Bink limitations.
- [Host GameInput-style input model](runtime/gameinput-host.md) — Deterministic synthetic devices, timestamped snapshots, callback dispatch, bounds and explicit ABI/HID limits.
- [Synthetic guest HID, SetupAPI and DirectInput 8](runtime/hid-setupapi-dinput8.md) — Report descriptors, session device discovery, report transfers, guest callbacks, buffered input and synthetic force feedback.
- [Host media synchronization and guest Media Foundation](runtime/media-sync.md) — Exact sample-clock conversion, bounded native H.264 and AAC/PCM decoding with presentation ordering and seek, synthetic-VFS source readers, and guest WASAPI/DXGI playback evidence.

## Testing, validation, and benchmarks

- [Testing and acceptance index](testing/README.md) — Entry point for test procedures, evidence and review records.
- [Vertical acceptance](testing/acceptance.md) — Original guest workloads for milestones V1 to V8, their evidence records and blocked cases.
- [AMD RDNA2 desktop GPU (gfx1030) form acceptance](testing/shader-form-acceptance.md) — Independence, command, log and promotion rules for fixture-verified instruction forms.
- [Engineering progress](progress.md) — Verification commands, metric definitions, and open release gates.
- [Compiled SIMD guests and CPU feature discovery](testing/cpu-extensions.md) — Dual-engine PE witnesses, state preservation and the current instruction and capability gaps.
- [CPU test runtime and shard selection](testing/cpu-coverage.md) — Measured CPU gate cost and deterministic test-target shards.
- [Test inventory comparison](testing/test-inventory.md) — Detect missing or newly ignored Cargo tests across commits.
- [Static import gap re-probe](diagnostics/import-audit/reprobe.md) — Group current registry bindings from a saved snapshot by the frozen audit's startup clusters, without guest execution.
- [Persistent resource and translated rendering acceptance](testing/x9-acceptance.md) — Pinned upstream tests, native ARM64 results and unsupported cases.
- [Baseline acceptance](testing/phase-02-baseline.md), [Phase 01 assurance](testing/phase01-assurance.md), and [independent reviews](testing/review-log.md) — Candidate-specific results and release findings.
- [LLVM ARM64/gfx1030 integer cross-check](testing/llvm-xcheck.md) — Supplemental compiler evidence, its synthetic ABI mapping and Metal readback limits.
- [Structured startup reports](testing/startup-reports.md) — Interpret the CLI worker’s live startup stages and termination details.
- [Gate A: a compiled C program](testing/gate-a.md) — The two milestones, what the A1 and A2 tests check and what they do not show.
- [Application fixture runner](../scripts/compat/README.md) — Run selected original fixture tests and compare their recorded outcomes.
- [Mutation testing](testing/mutation.md), [fuzzing](testing/fuzzing.md) and [benchmark protocol](testing/benchmarks.md) — Test sensitivity, fuzz targets and seed corpora, benchmark inputs, and timing requirements.

## Research and engineering decisions

- [Public sources](research/sources.md), [RDNA 2 notes](research/rdna2.md), and [Xbox GPU evidence](research/xbox-gpu.md) — Specifications, evidence scope, and unknown console behavior.
- [RDNA 2 guide errata](research/rdna2-errata.md) — The defects, ambiguities and undefined helpers in AMD's RDNA 2 guide, and the reading Xenora adopts for each.
- [Shader inputs](research/shader-containers.md) and [risk register](risk-register.md) — Input provenance and unresolved engineering risks.
- [Texture format inventory](research/texture-formats.md) — Formats and layouts by stage (decode, layout, native upload, sampling, guest), their public specifications, unknowns and ranked follow-ups.
- [Xbox Series X|S executable startup](research/xbox-launch.md) — Experimental manifest preflight, PE32+ startup audit, and console research blockers.
- [Exception and unwind requirements](research/exception-handling.md) — The Windows x64 exception and unwind ABI mapped to missing guest runtime pieces, measured probe results, unknowns, a fixture plan and ranked follow-ups.
- [Public XAudio2 runtime boundary](research/xaudio2-boundary.md) — Initial public-documentation research on voice roles, buffer semantics and validation limits. The current implementation is documented in the guest audio runtime.
- [Synthetic integration and upstream evidence](research/synthetic-integration.md) — Audited source snapshots and remaining commercial startup prerequisites.

## Security, licensing, and contributions

- [Threat model](threat-model.md) and [security reporting](../SECURITY.md) — Execution limits and disclosure instructions.
- [Legal scope](legal.md), [dependency licensing](licenses.md), and [third-party notices](../THIRD_PARTY_NOTICES.md) — Input policy, attribution, and redistribution findings.
- [Contribution guidelines](../CONTRIBUTING.md) — Original authorship, Developer Certificate of Origin sign-off, and evidence requirements.
- [Agent task queue](coordination/agent-tasks.md) — Areas, claiming, leases, upstream sync, verification and the security model for parallel contributors and coding agents.
- [Operation Ascension campaign tracker](coordination/ascension-tracker.json) — Machine-readable work packages with ownership state, assignment side, state, evidence class, dependencies, tests and limitations. It separates the maintainer’s CPU, DBT, startup-research, XTRE, Metal and vertical lanes from runtime work transferred to Catminou. Use `python3 scripts/audit/campaign_tracker.py --check` locally, `--sync` to reconcile PR and issue states from upstream, and `--dashboard` for state and completion counts.
- [Input and playability campaign](coordination/input-campaign.md) — Campaign F progress: the host input router, keyboard and mouse translation, planned controller, app and replay work, and hardware evidence.
- [CPU/runtime expansion campaign ledger](coordination/cpu-campaign-ledger.md) — Progress ledger for the Xenora native CPU and runtime compatibility campaign: starting/current commits, completed batches, new forms, verification evidence and the next implementation target.
- [Infrastructure QA ownership](coordination/infrastructure-qa-ownership.md) — Non-overlapping paths for infrastructure and QA tooling.
- [Agent queue smoke evidence](coordination/agent-queue-smoke.md) — Live Actions results from the disposable smoke repository.
- [Infrastructure QA tooling](testing/infrastructure/README.md) — Advisory orchestration, PR validation, benchmark analysis and release checks.
