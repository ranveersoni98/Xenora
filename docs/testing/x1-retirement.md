# X1 prototype retirement record

`experiments/x1` was a standalone prototype that predates the production loader,
CPU, service and Metal crates. It has been removed. This page records the audit
of every tracked prototype file, where each behavior is covered now, and which
artifacts were retained. It is a synthetic local-development record: no Xbox
hardware, authenticated SDK material, commercial executable, game execution,
Microsoft binary comparison or independent acceptance is claimed.

## Coverage audit

The retired workspace had 40 tracked files. Production coverage was compared by
subsystem, not by filename alone.

| Retired file or group | Covered by |
| --- | --- |
| `Cargo.toml`, `Cargo.lock`, `README.md` | Root workspace `Cargo.toml`; this record replaces the prototype guide. |
| `fixtures/check.sh`, `fixtures/x1.s`, `fixtures/wrap.bin`, `fixtures/nonwrap.bin` | Relocated to `fixtures/pe/x1-legacy/`; the CPU tests below cover wrap, non-wrap and malformed fetch. |
| `fixtures/pe_fixture.py`, `fixtures/x2.py`–`x6.py`, `fixtures/x2.exe`–`x6.exe` | Relocated to `fixtures/pe/x1-legacy/`; `crates/loader/tests/pe_validation.rs` parses and maps every image and CI verifies every generator. |
| `src/cpu.rs`, `src/cpu/tests.rs`, `src/interp.rs` | `crates/loader/src/cpu.rs`, `x86_decode.rs`, `x86_exec.rs`, `x86_table.rs`; `crates/loader/tests/bootstrap.rs`, `cpu_*.rs`, `generated_conformance.rs` and the dual-engine checks in `crates/loader/src/dbt.rs`. |
| `src/fixture.rs` | Production test helpers in `crates/loader/tests/support/mod.rs` and the authored fixture packages under `fixtures/pe/`. |
| `src/pe.rs`, `src/pe/tests.rs` | `crates/loader/src/pe.rs`; `crates/loader/tests/pe_validation.rs`, `export_table.rs` and the package-loading tests. |
| `src/loader.rs`, `src/mem.rs` | `crates/loader/src/loader.rs`, `runtime.rs`, `package.rs`, `module_*.rs` and `memory.rs`, with page-permission, mapping and package-isolation tests. |
| `src/graphics.rs`, `src/x3.metal`, `src/x3.rs`, `src/x4.rs` | `crates/shader`, `crates/metal`, `crates/loader/src/graphics.rs`, `services/graphics.rs`, and tests `guest_graphics_path`, `hosted_graphics_path`, `graphics_textures`, `graphics_fences` and the native Metal suites. |
| `src/x5.rs`, `src/x6.rs` | `crates/loader/tests/cpu_loop.rs`, `cpu_compare.rs`, `bootstrap.rs`, `gate_a1.rs` and `gate_a2.rs`; production service handlers replace the two ad hoc callbacks. |
| `src/x7.rs` | `crates/loader/src/import_table.rs`, `module_binding.rs`, `module_graph.rs` and `module_iat.rs`; `crates/loader/tests/module_binding.rs` pins named and ordinal slots, overlap and refusal; `crates/cli/tests/run_program.rs` checks an import nobody provides. |
| `src/x8.rs` | `crates/metal/tests/native_compute.rs` and `crates/metal/tests/native/guest_buffer.rs`; production compute validation checks guest buffers, bounds and native readback. |
| `src/x9.rs`, `src/x9/draw.rs`, `src/x9/texture.rs`, `src/x9/tests.rs` | `crates/loader/src/graphics.rs`, `services/graphics.rs`; tests `shared_resource_lifecycle`, `guest_textured_path`, `graphics_textures`, `crates/metal/tests/native/texture*.rs` and `crates/ffi/tests/resources.rs`. |
| `src/main.rs` | The `xenora` CLI in `crates/cli` and the dedicated integration tests in `crates/cli/tests/` and `crates/loader/tests/`. |
| `tests/compat_fixtures/build.sh`, `import_guest.c`, `compute_guest.c`, `resource_guest.c`, `verify.sh`, `verify-compute.sh`, `verify-resources.sh` | These built only the X7–X9 prototype driver inputs and have been removed with it. Their named-import, compute and resource contracts are covered by the production tests named above. All other fixture sources and build scripts in that directory remain in use. |

No production crate depended on the retired workspace. It was outside the root
Cargo workspace and had its own manifest, lockfile and CI commands; those CI
commands were removed with it.

## Preserved historical evidence

These are historical synthetic results recorded before the prototype was
retired. They are not current acceptance evidence and should not be read as
hardware or title compatibility.

- X1 reported eight tests, including six fault cases, and produced the expected
  output words 42 and `0xffffffff` on its ARM64 driver.
- Independent X2 review reported 16 passing tests, service 1 changing 41 to 42,
  resumption at `0x140001007`, wraparound and rejection before retirement.
- X6 reported stored words 0, 2, 4 and 6 with 12, 16, 20 and 24 retired
  instructions.
- X7 reported the positive transform `[2, 5, 11]` becoming `[4, 10, 22]`, exit
  status 36 and pre-entry refusal of an unresolved import.
- X8 and X9 reported local Apple Silicon compute and offscreen readback using
  authored shaders and synthetic guest commands.

The byte-built images and encodings behind those reports remain reproducible
from `fixtures/pe/x1-legacy/`. The driver sources and its three dedicated
verify scripts are removed because the corresponding production tests exercise
the same boundaries with stronger validation and no separate workspace.

## Evidence boundary

The retained fixtures and coverage table describe Xenora's own synthetic
contracts. They do not establish Windows, Xbox, console SDK, commercial-title
or independent acceptance behavior.
