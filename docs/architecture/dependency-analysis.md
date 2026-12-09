# Dependency and coupling analysis (SKYFALL V74, read-only)

Derived from `cargo metadata --no-deps` path-dependency edges at the V74
baseline. The crate graph is a DAG (no cycles), but two crates act as hubs
and several layering smells concentrate merge risk.

## Crate dependency edges (internal only)

```
xenora (cli)     -> decoder, import-gen, isa, loader, metal, profile, ref, save, shader, texture
xenora-acceptance-> cli, loader, metal, ref, shader, texture, xtre
xenora-xtre      -> cli, loader
xenora-loader    -> audio, frame, metal, profile, save, shader, texture, xaudio2
xenora-ffi       -> input, loader, metal, shader
xenora-input     -> loader
xenora-metal     -> frame, ref, shader, texture
xenora-shader    -> decoder
xenora-decoder   -> isa (+ dev: ref)
xenora-streaming -> metal
xenora-benchmarks-> frame, isa, metal, ref, shader
xenora-semantic-review -> metal, ref, shader
leaves (no internal deps): audio, gameinput, import-gen, isa, media,
                           package-vfs, profile, ref, save, texture, xaudio2
```

## Coupling risks

1. **`xenora-loader` is the hub.** Eight internal dependencies plus reverse
   edges from cli, ffi, input, and xtre. Any loader API change (imports,
   services, memory) ripples into four consumers. Its `services.rs` index
   (138 submodules) and `d3d12_device.rs`/`graphics.rs` monoliths are where
   Phoenix waves have accumulated; see `module-migration-map.md`.
2. **`xenora` (cli) depends on nearly everything**, including dev-considered
   crates (`ref`, `texture`). Doctor self-tests legitimately use
   save/import-gen/decoder, but the runner's fixture constants pull loader
   and shader into every CLI build. A future `xenora-cli-core` split is
   possible but **not recommended now** (no measured build problem justifies it).
3. **`xenora-input -> xenora-loader` inverts the expected layering**: a leaf
   input model depends on the runtime hub, likely for guest types. Candidate
   for a small `guest-types` extraction in the restructuring campaign (S/M).
4. **`xenora-metal -> xenora-shader`** couples the backend to the compiler's
   public types. Acceptable today (Metal consumes `CompiledShader`), but it
   is why shader splits cannot land without Metal coordination.
5. **`xenora-shader -> xenora-decoder` and `decoder -> isa`** is a clean
   chain; the decoder's dev-dependency on `ref` is the intended
   independent-oracle direction and should stay dev-only.
6. **Leaf crates are healthy.** save, media, import-gen, package-vfs,
   gameinput, profile, texture, audio, xaudio2 have no internal deps and
   are independently testable — the SKYFALL-owned set. Keep them leaves.

## Generated-data coupling

`crates/isa/data/rdna2.jsonl` → `rdna2_meta.rs`/`semantics` (generator +
pinned SHA-256), `crates/loader/runtime/services.txt` → `runtime_table.rs`
+ `docs/runtime/inventory.*`, `crates/isa/semantics/rdna2/*.toml` →
`semantics_gen.rs`. The V73.2 snapshot deletion showed the failure mode:
generated Rust committed without its snapshot breaks `--check` forever.
Recommendation: CI already checks all of these; keep the snapshot files
immutable-by-convention and never delete a generator input in an
integration commit (see `refactoring-roadmap.md` Phase 0).

## Module-level coupling inside oversized files

From the item maps: files with both many `impl` blocks and many type
definitions (`loader/graphics.rs` 46 structs/23 impls, `shader/lib.rs`
231 items, `metal/render.rs` 21 impls) are the true multi-responsibility
risks. Conversely `services.rs` (138 `mod` declarations, 22 consts) and
`isa/lib.rs` (22 enums defining the generated table's vocabulary) look
large but are cohesive indexes/vocabularies — splitting them would add
coupling, not remove it.
