# Proposed future repository tree (SKYFALL V74 proposal — not yet implemented)

This is a proposal produced by the read-only V74 audit. **No files have been
moved, split, renamed, or deleted.** Crate boundaries are preserved except
where a dependency note says otherwise. Evidence: `oversized-inventory.json`
(152 files >1,000 lines; 96 handwritten production files) and
`oversized-file-audit.md` (per-file item maps).

## Principles

1. Split by responsibility that already exists in the code (item clusters,
   section banners, submodules), never by line count alone.
2. Rename `phoenix_v*` / wave-numbered modules to the responsibility they
   implement; keep attribution in Git history and `CHANGELOG.md`, not in
   filenames.
3. Keep generated artifacts (`rdna2_meta.rs`, `semantics_gen.rs`,
   `runtime_table.rs`, `docs/runtime/inventory.*`, `crates/isa/data/`) as
   generated files with a named generator — never hand-split them.
4. No `utils.rs`/`helpers.rs`/`common.rs`: every module name below is a
   domain noun already used by the code it would contain.

## Proposed tree (changes from current tree marked `*`)

```
crates/
  audio/            (unchanged)
  cli/src/
    doctor.rs, doctor_devices.rs        (V73.2/V74: host+Metal facts, build revision)
    runner.rs                           -> runner/mod.rs + arguments.rs*, session_lifecycle.rs*,
                                           fixtures.rs*, diagnostics.rs* (existing runner_diagnostics/)
    bin/                                (unchanged)
  decoder/src/
    lib.rs                              -> lib.rs (public API, decode entry points only)
      sop.rs*        scalar_* functions (scalar_alu, scalar_source, branch_target)
      vop.rs*        vop2_registers and VOP families
      buffer_ops.rs* buffer_operands, typed_buffer_operands, scalar_buffer_load*
      image_ops.rs*  image_sample_operands
      (decode_gfx1030 dispatcher stays in lib.rs)
  ffi/src/
    lib.rs                              -> lib.rs (session table, ABI constants, exports registry)
      audio.rs*      AudioSubsystem + xenora_session_audio_* exports
      vfs.rs*        VfsSubsystem + xenora_session_vfs_* exports
      resources.rs*  ResourceSlot + texture/resource exports
      fixtures.rs*   trusted-fixture inspect/run exports
    frame_loop.rs, input.rs, input_recognize.rs   (unchanged)
  frame/ isa/ media/ package-vfs/ profile/ save/ import-gen/ gameinput/ input/  (unchanged crates)
  isa/src/
    lib.rs (type definitions only), meta.rs, primitive.rs, rdna2.rs (unchanged)
    data/rdna2.jsonl, semantics/        (generated data, restored V73.2)
  loader/src/
    services.rs                         -> stays a thin re-export hub (138 submodules already)
    services/
      d3d12_device.rs (16,367 lines)    -> device/mod.rs, command_list.rs*, fence_sync.rs*,
                                           descriptor_heaps.rs*, resource_creation.rs*,
                                           pipeline_state.rs*, validation.rs*
      graphics.rs (12,642)              -> graphics/mod.rs, handles.rs*, resources.rs*,
                                           fences.rs*, lifetimes.rs* (existing graphics/ dir grows)
      dbt.rs (8,910)                    -> dbt/mod.rs, block_translation.rs*, metrics.rs*,
                                           fault_diagnostics.rs* (existing cpu/, dbt_cache.rs stay)
      memory.rs (6,601)                 -> memory/mod.rs, sparse_storage.rs*, budgets.rs*,
                                           permissions.rs* (existing memory_ledger.rs stays)
      winhttp.rs / winsock.rs / files.rs / crt*.rs / modules.rs / com*.rs
                                        -> keep one file per service family; split only the
                                           internal validation helpers when a second consumer appears
      phoenix_v44_graphics.rs           -> graphics/native_pipeline_bridge.rs* (rename only)
    runtime_table.rs                    (generated — unchanged)
    x86/                                (instruction tables: data, unchanged)
  metal/src/
    compute.rs (2,843)                  -> compute/mod.rs, pipeline_cache.rs*, buffer_pool.rs*,
                                           bc_readback.rs* (existing graphics_pass.rs stays)
    render.rs (2,860)                   -> render/mod.rs, geometry.rs*, fences.rs*,
                                           validation.rs*, texture_bindings.rs*
  ref/src/
    lib.rs (8,987)                      -> lib.rs (reference entry + errors), scalar_ops.rs*,
                                           vector_ops.rs*, buffer_ops.rs*, lds_ops.rs*,
                                           control_flow.rs*, texture_sampling.rs (existing submodule stays)
  shader/src/
    lib.rs (10,399)                     -> lib.rs (public compile API), lifter_scalar.rs*,
                                           lifter_vector.rs*, memory_provenance.rs*,
                                           control_flow.rs*, validation.rs*
    phoenix_v34_divergent.rs            -> exec_divergence.rs* (rename only)
    phoenix_v35_wave.rs                 -> wave_execution.rs* (rename only)
    phoenix_v36_graphics.rs             -> graphics_lifter.rs* (rename only)
    phoenix_v36_wave.rs                 -> wave_lifter.rs* (rename only)
    phoenix_v66_dynamic.rs              -> dynamic_descriptors.rs* (rename only)
    native_wave64.rs, wave64_execution.rs -> wave64/ (merge review first; do not merge blindly)
  streaming/ texture/ xtre/ xaudio2/    (unchanged crates)
benchmarks/   (unchanged; driven via scripts/benchmark.sh + scripts/sentinel/bench.py)
scripts/
  audit/          (+ sentinel_inventory.py from V74)
  sentinel/       (V74: log_analyzer.py, crash_report.py, regression_bisector.py, bench.py)
tests/          (unchanged layout)
docs/architecture/  (this proposal set)
fixtures/       (unchanged)
app/  tools/  fuzz/  .github/   (unchanged layout; issue forms modernized in V73.2)
```

`*` = proposed new module. Estimated sizes and the exact item-to-module
mapping are in `module-migration-map.md`; sequencing and risk are in
`refactoring-roadmap.md`.
