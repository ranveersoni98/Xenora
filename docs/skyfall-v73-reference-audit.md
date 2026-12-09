# SKYFALL V73 reference audit

This record states what SKYFALL V73 actually examined before changing code.
It is deliberately narrower than the list of repositories named in the
campaign brief: anything not inspected is marked as such, and no external
code was copied.

## Repository state (verified with `git` and `gh` in this session)

- Default branch of `ranveersoni98/Xenora` is `main`; `origin/main` was
  `1fce920e7` when fetched.
- PR #3060 (`feat/phoenix-v70-first-draw-recovery`, head `a6e165072`) is
  **merged into `fix/wave101-109-recovery`**, not into `main`
  (merge commit `19d57bdbf`, 2026-12-09). SKYFALL branches from that
  integration revision.
- Open Phoenix PRs were inventoried (#3092, #3057, #3049, #3045, #2857,
  #2855, #2853, #2851, #2850, #2847, #2843, #2841, #2835, #2834, #2829,
  #2827, #2804, #2802, #2800, #2798, #2796, #2790, #2783, #2779, #2777,
  #2774, #2767, #2762, #2759 at audit time). Only #3045 touches a requested
  SKYFALL path (`crates/import-gen/src/typed.rs`); that file was left alone.
- Open-issue search for save/import/FFI/decoder/media titles surfaced the
  existing save queue (#3086, #3080, #3076, #3073, #3071, #3067, #3062,
  #3059, #3052, #3050, #3048, #3044, #3041, #3029, #3028, #3026, #3024,
  #3014) and media item #3007. Titles were examined via search output; full
  threads were not re-audited, and several listed items are already
  implemented in the current `xenora-save` (atomic publication, rollback
  export, session isolation), which `tests/save.rs` covers.

## In-repository sources actually read

- `AGENTS.md`, `CHANGELOG.md` `[Unreleased]`, `docs/interfaces.md`,
  `docs/progress.md`, `docs/README.md`.
- Full sources of `xenora-save`, `xenora-media`, `xenora-import-gen`
  (`parse`, `codegen`, `manifest`, `lib`, binary entry point),
  `xenora-decoder` public API, and the relevant `xenora-ffi` surfaces
  (`src/lib.rs` session/audio exports, `include/xenora.h` wire structs,
  `tests/abi_boundary.rs`).
- Workspace inventory from `cargo metadata --no-deps --format-version 1`
  (24 packages; actual names: `xenora-save`, `xenora-import-gen`,
  `xenora-ffi`, `xenora-decoder`, `xenora-isa`, `xenora-media`,
  `xenora-frame`, `xenora-profile`, `xenora-package-vfs`,
  `xenora-gameinput`, `xenora-xaudio2`, `xenora-audio`, `xenora-input`,
  `xenora-loader`, `xenora-shader`, `xenora-metal`, `xenora-texture`,
  `xenora-streaming`, `xenora-ref`, `xenora-xtre`, `xenora`, `xenora-acceptance`,
  `xenora-semantic-review`, `xenora-benchmarks`).

## Public specifications relied on (already cited in-tree)

- ISO C `abs`/`labs` and character-classification functions for the
  import-gen dispatch fixes; `abs(INT_MIN)` is undefined behavior in C, so
  the generated host handler uses `wrapping_abs` to stay panic-free.
- The C locale printable set (`0x20..=0x7e`) for `isprint`, matching
  `is_ascii_graphic() || c == ' '`.
- RFC 4180-style CSV quoting as already implemented by the probe/manifest
  round trip in `crates/import-gen/src/parse.rs`.
- Public XGameSave documentation as the behavioral model cited by
  `xenora-save`'s own module docs; no guest save ABI is implemented.
- AMD gfx1030 encodings as encoded in the in-repository ISA corpus and
  fixtures (the new decoder tests reuse words from the authored fixture
  corpus, e.g. branch-into-literal and `s_end_program`).

## External reference repositories in the brief

The twelve repositories listed in the SKYFALL brief (MiniXS, xcl-mac,
ScarlettMac, ReVictory-RDNA3, the larp variants, VIctory-xmem, ReVIctory,
longroad, MiniVI, victory-bogdy, larp-amd) were **not cloned, fetched, or
audited in this session**, and no code or assets were taken from them. The
campaign's graphics audit belongs to Phoenix V72.5; SKYFALL's changes are
derived from in-repository sources and the public specifications above.
Recording them as unexamined is intentional: transferable patterns, if any,
remain a future research task rather than an implicit claim.

## Defects found and fixed (each with a regression test)

1. Import-gen generated Rust interpolated untrusted module/symbol/note text
   raw into string literals and comments (`crates/import-gen/src/codegen.rs`).
   Fixed with debug-escaped literals and single-line comments.
2. Import-gen CSV parsing silently dropped malformed rows, coerced invalid
   `iat_rva` values to 0, ignored a UTF-8 BOM, and read unbounded inputs
   (`crates/import-gen/src/parse.rs`). Fixed with size/record bounds and
   line-numbered errors.
3. Import-gen output files were written non-atomically and had no
   check-only mode. Fixed with staged rename writes and
   `GeneratedFiles::stale_files` / `xenora_import_gen::check`.
4. Generated `abs` handler could panic the host on `INT_MIN` in debug
   builds; `isprint` accepted bytes `0x80..=0xff`. Fixed in the dispatch
   expressions.
5. Save `submit` cloned every staged blob a second time while applying the
   update. Fixed by moving staged bytes into the snapshot.
6. FFI `xenora_session_audio_init` reset the queue and underrun counter on
   re-init but kept the submitted-byte total, volume, and mute state.
   Fixed so re-init starts a coherent fresh stream.

## Not examined / not claimed

- No leaked, proprietary, or unauthorized executables, assets, or captures
  were obtained or used anywhere in this campaign.
- No Xbox hardware, commercial title, or guest-execution claim is made.
- GPU/Metal execution, the full workspace suite, and release builds were not
  run for SKYFALL changes; see the handoff for the exact targeted evidence.
