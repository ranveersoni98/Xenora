# Module migration map (proposal — nothing below has been moved)

Evidence base: `oversized-inventory.json` item maps (column-0 declarations).
"Items" counts are from that extraction. Difficulty: S = mechanical move
behind the existing module boundary, M = shared types/helpers must be
extracted first, L = deep coupling or active Phoenix work (coordinate or
defer). **Every loader/shader/metal/decoder row is Phoenix-owned today:
proposal only, execute in the separately authorized restructuring campaign
after Phoenix integration.**

## Highest-priority splits (justified by item diversity)

| Current file (lines, items) | Proposed modules (responsibility → contents) | Difficulty | Phoenix conflict |
| --- | --- | --- | --- |
| `crates/loader/src/services/d3d12_device.rs` (16,367; 109 fn, 33 const, 101 embedded tests) | `device/mod.rs` Keep/com object scaffolding (`Kind`, IIDs, `Device`); `command_list.rs` list/allocator/fence commands; `descriptor_heaps.rs` RTV/CBV/SRV/UAV heap types; `resource_creation.rs` `ResourceInfo`, placed/committed resources; `validation.rs` descriptor/shape validators shared with `graphics.rs` | L | **Active** — V72.5 core file |
| `crates/loader/src/graphics.rs` (12,642; 46 struct, 23 impl, 19 enum) | `graphics/mod.rs` backend trait + handles; `resources.rs` `GraphicsResource`, descs; `fences.rs` fence/wait machinery; `lifetimes.rs` sequential descriptor lifetime tracking | L | **Active** |
| `crates/shader/src/lib.rs` (10,399; 231 items, 47 static) | `lib.rs` public API (`CompiledShader`, `CompileOptions`, `CompileError`); `lifter_scalar.rs` scalar lifting/provenance (`Value`, `AffineIndex`); `lifter_vector.rs` VOP lifting; `memory_provenance.rs` `MemoryFootprint`, `footprints_overlap`; `validation.rs` register-init/termination checks | L | **Active** |
| `crates/ref/src/lib.rs` (8,987; 67 fn, 29 enum) | `lib.rs` entry/errors; `scalar_ops.rs`, `vector_ops.rs`, `buffer_ops.rs` (`load_subword`, stores), `lds_ops.rs` (DS enums already named), `control_flow.rs` branch handling | M | Owned by Testing per `AGENTS.md`; coordinate |
| `crates/loader/src/dbt.rs` (8,910; 117 tests, 39 unsafe) | `dbt/mod.rs` engine; `block_translation.rs` emitters; `metrics.rs` `DbtMetrics`, `HotBlockProfiler`; `fault_diagnostics.rs` `guest_fault_context`, `emit_fault_diagnostics` | L | **Active** (CPU/DBT) |
| `crates/loader/src/memory.rs` (6,601; 66 items, 59 tests) | `memory/mod.rs` `GuestMemory`; `sparse_storage.rs` `SparsePageStorage`; `budgets.rs` wave budgets (`Wave50Budget`, env parsing) | M | Shared with Phoenix memory work |
| `crates/decoder/src/lib.rs` (3,751; 63 fn) | `lib.rs` `decode`/`decode_at`/`DecodeError`; `sop.rs` `scalar_*`; `vop.rs` `vop2_registers`+families; `buffer_ops.rs` `buffer_operands` family; `image_ops.rs` `image_sample_operands` | M | **Active** — Phoenix reserved in V73; SKYFALL tests only |
| `crates/ffi/src/lib.rs` (3,577; 206 unsafe, 74 const) | `lib.rs` session table + ABI constants; `audio.rs` `AudioSubsystem`+exports; `vfs.rs` `VfsSubsystem`+exports; `resources.rs` texture/resource exports; `fixtures.rs` trusted-fixture exports | M | SKYFALL-owned — candidate for first executed split in a future campaign |
| `crates/cli/src/runner.rs` (2,536; 61 items) | `runner/mod.rs` entry; `arguments.rs` CLI parsing consts/helpers; `session_lifecycle.rs`; `fixtures.rs` (`FIXTURE`, `SERVICES_FIXTURE`) | M | CLI is shared; coordinate |
| `crates/metal/src/render.rs` (2,860; 72 items, 41 unsafe) | `geometry.rs` streams/validation; `fences.rs` `MetalRenderFence`; `validation.rs` binding validators; `texture_bindings.rs` | M | **Active** |
| `crates/metal/src/compute.rs` (2,843; 72 items) | `pipeline_cache.rs` `CachedPipeline`, `ComputePipeline`; `buffer_pool.rs` `BufferPool`, `IdleBuffer`; BC readback constants/functions stay in `bc_readback.rs` | M | **Active** |
| `crates/isa/src/lib.rs` (2,786; 22 enum, 17 impl) | Keep mostly whole: the item map is type definitions for the generated tables. Optional: `operands.rs` (`VectorSource`, `ScalarSource`, DPP types) | S | ISA shared |
| `crates/save/src/lib.rs` (1,570) | Cohesive single-module design (snapshot format + provider + sessions). Optional future: `sessions.rs` for `open_session`/`list_sessions` cluster | S | SKYFALL-owned; **not justified now** — coupling is the design |

## Rename-only candidates (no behavior change, attribution preserved in git log/CHANGELOG)

| Current | Proposed name | Why |
| --- | --- | --- |
| `crates/loader/src/phoenix_v44_graphics.rs` | `graphics/native_pipeline_bridge.rs` | Name should state the bridge it implements |
| `crates/shader/src/phoenix_v34_divergent.rs` | `exec_divergence.rs` | Responsibility already documented as EXEC divergence |
| `crates/shader/src/phoenix_v35_wave.rs` | `wave_execution.rs` | — |
| `crates/shader/src/phoenix_v36_graphics.rs` | `graphics_lifter.rs` | — |
| `crates/shader/src/phoenix_v36_wave.rs` | `wave_lifter.rs` | — |
| `crates/shader/src/phoenix_v66_dynamic.rs` | `dynamic_descriptors.rs` | — |

## Shared-state and coupling notes (V74.1 semantic review)

Verified against the item maps and source, per top file:

- `loader/services/d3d12_device.rs` — shared mutable state is per-device
  COM object tables behind generation-checked handles; the 101 embedded
  tests exercise service entry points, so any split must keep the
  `Kind`/IID registry and handle generation in one module (`device/mod.rs`)
  to avoid circular imports between heap, list, and resource code.
- `loader/graphics.rs` — descriptor lifetime state is sequential and
  cross-cutting (roots, heaps, fences); `lifetimes.rs` must stay downstream
  of `resources.rs`, never the reverse.
- `shader/src/lib.rs` — provenance types (`Value`, `AffineIndex`,
  `MemoryFootprint`) are the shared vocabulary of every lifter; extract
  `memory_provenance.rs` first or the split creates a cycle.
- `loader/dbt.rs` — the unsafe boundary is the driver/callback pair
  (39 `unsafe` occurrences); `fault_diagnostics.rs` is separable, the
  emitter core is not.
- `decoder/src/lib.rs` — pure functions over borrowed bytes with one
  shared `word()` helper; the lowest-risk Phoenix-owned split (M→S once
  delegated).
- `ffi/src/lib.rs` — the only global shared state is the `SESSIONS` mutex
  table; subsystem modules must receive `&mut Slot` slices, never lock the
  table themselves (deadlock + callback reentrancy risk).
- `save/src/lib.rs` — one lock file + snapshot protocol; deliberately not
  split (see below).

## Long-term audio subsystem organization (proposed, not implemented)

```
Guest XAudio2 / WASAPI (loader services, guest ABI)
        |
        v
xenora-xaudio2  (engine/voices/mixer — guest semantics, host-independent)
        |
        v
loader::services::xaudio2_audio  (shared quantum render + backend selection
                                  policy: automatic/explicit/offline, diagnostics)
        |
        +--> xenora-audio ring (lock-free bounded queue, realtime-safe)
        |         |
        |         v
        |    xenora-audio native (CoreAudio AudioUnit driver thread)
        |
        +--> offline capture (deterministic tests, take_guest_audio_samples)
```

Known duplication to consolidate in that future campaign: the FFI crate's
session `AudioSubsystem` queue is a second, host-side PCM queue used by the
native app path, independent of the loader ring. They serve different
callers (guest-rendered vs app-submitted PCM), so unification means a shared
ring type in `xenora-audio`, not merging the guest pipeline into FFI.

## Explicitly do not split

- Generated files: `crates/isa/src/semantics_gen.rs` (24,285 lines),
  `crates/loader/src/runtime_table.rs` (23,223), `crates/isa/src/rdna2_meta.rs`,
  `docs/runtime/inventory.json` (40,745), `crates/loader/runtime/services.txt`
  (9,580), `crates/loader/x86/instructions.toml`, `crates/isa/data/rdna2.jsonl`.
  Size is data volume, not design debt.
- `crates/loader/src/services.rs` (13,330) is already a thin index of 138
  submodules; the fix is per-service splits (above), not hub surgery.
- `crates/save/src/lib.rs`: one cohesive transactional design; splitting
  would scatter the commit protocol.
