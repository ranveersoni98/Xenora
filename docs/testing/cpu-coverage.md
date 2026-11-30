# CPU test runtime and shard selection

This page records what the CPU test gate costs and describes
`scripts/cpu-tests.sh`, which splits that gate into deterministic shards. The
shards are a convenience for local iteration and parallel runners. They do not
replace any gate: `cargo test --locked --workspace` stays the full CPU gate, and
`scripts/test-gpu.sh` stays the GPU gate.

## CPU and loader regression map

This map points to original regression cases at
[`89fc8bd6`](https://github.com/ranveersoni98/Xenora/tree/89fc8bd6c7f9441aefdba9bbfc129a53d4cd268d).
Start with the row closest to a change, then run the covering suite. The
[instruction registry](../cpu/instruction-registry.md) lists declared forms.
The tables here link specific operand, state and failure checks to their
assertions. The width and addressing details apply to the listed fixtures.

### Instruction execution

**Native lowering** means that the ARM64 dynamic binary translator (DBT) emits
the instruction's operation without dispatching it through the shared interpreter
semantics. **Shared semantics** means that the DBT dispatches the instruction
to the same Rust semantics used by the interpreter. A two-engine comparison
on shared semantics still needs expected values derived separately from that
implementation. **Interpreter only** identifies a decoded operation the DBT
refuses. The [DBT rules](../../crates/loader/src/dbt.rs) define those boundaries.

| Form and path | Width and addressing in the fixtures | Observed state and faults |
| --- | --- | --- |
| `ADC`, native for unlocked 32- and 64-bit forms without a memory operand, shared for the other tested forms | 8-, 16-, 32- and 64-bit register and immediate cases, plus indexed memory sources and destinations | Both engines compare the result and arithmetic flags with a bitwise reference, including carry input and output. The separate read-modify-write test checks a read-only destination and unchanged CPU state after the fault. [Assembly](../../crates/loader/tests/x86/integer.txt) · [Assertions](../../crates/loader/tests/x86_integer.rs) |
| Legacy `MOVDQA` and `MOVDQU`, native | 128-bit vector register moves and indexed loads and stores | The alignment test checks that misaligned `MOVDQA` faults with CPU state and memory unchanged, and that `MOVDQU` accepts the tested offsets. Focused fault tests check the access type and first bad byte. The execution sweep compares flags and memory bytes. [Assembly](../../crates/loader/tests/x86/vector.txt) · [Assertions](../../crates/loader/tests/x86_vector.rs) |
| `DIVSS`, shared | Binary32 scalar, register or four-byte indexed memory source | Both engines check result bits, preserved upper XMM bits, and the MXCSR floating-point control and status register against exact-fraction reference vectors. Unmasked register-source exceptions check zero retired instructions, unchanged destination and the expected status bits. [Assembly](../../crates/loader/tests/x86/float.txt) · [Assertions](../../crates/loader/tests/x86_float.rs) |
| `VPSLLVD`, shared | 128- and 256-bit vectors with 32-bit lanes, register and indexed memory counts | The reference tests lane values, cases where operands overlap, and zeroing of the upper YMM half for 128-bit results. Guest integer flags and MXCSR are preserved. [Assembly](../../crates/loader/tests/x86/avx2.txt) · [Assertions](../../crates/loader/tests/x86_avx2.rs) |
| `CMPXCHG8B` and `CMPXCHG16B`, shared | 8- and 16-byte memory operands, including indexed addresses and an 8-byte case spanning two mapped regions | The hand-worked cases check match and mismatch state, ZF and preservation of the other arithmetic flags. A misaligned 16-byte operand raises general protection. Access faults preserve CPU state and the operand. [Assertions](../../crates/loader/tests/x86_cmpxchg_pair.rs) |
| `Jcc`, native | Short forward and backward branches and near forward branches | The branch tests cover every combination of the six arithmetic flags for each condition. A separate test covers unsigned branches after a compare in another block. [Assertions](../../crates/loader/tests/x86_integer.rs) |
| Raw `SYSCALL`, interpreter only | Fixed encoding with implicit registers | The interpreter returns a typed exit containing the guest's RAX value. The DBT refuses the operation. The fixture issues no host syscall. [Assertions](../../crates/loader/tests/x86_integer.rs) |
| `INT3`, statically identified and rejected by the execution decoder at this revision | One-byte opcode in a synthetic PE probe buffer | The probe reports the mnemonic and relative virtual address (RVA) of the blocker. The integer decoder test checks that the same opcode is rejected. [Probe](../../crates/loader/tests/probe_static.rs) · [Decoder assertions](../../crates/loader/tests/x86_integer.rs) |

The integer and vector sweeps compare decoded fixture forms with reference
models that consume assembly text. The integer suite includes a declaration
check that collects IDs from decoded fixture bytes and documents the forms
assigned to separate tests. Its execution sweep asserts the native or shared
DBT path for each case it runs. The floating-point and AVX2 suites cover
separate fixture corpora. Source inventories identify declared encodings and
fixture mnemonics. Execution evidence comes from the corresponding test result.

### PE loading and startup

| Stage | Original fixture and checked result |
| --- | --- |
| Parse and map | Portable Executable (PE) fixtures check that valid images parse and map. Synthetic header images check guest read access at the preferred and relocated bases, plus guest write and execute refusals. A static probe also checks successive truncations of the original runner PE. [Validation](../../crates/loader/tests/pe_validation.rs) · [Headers](../../crates/loader/tests/pe_headers.rs) · [Probe](../../crates/loader/tests/probe_truncation.rs) |
| Relocate | The original delay-import PE checks three relocated `DIR64` pointers in the import address tables, a skipped absolute entry and preserved terminators. The assertions read the mapped image before execution. [Fixture generator](../../fixtures/pe/delay-imports.py) · [Assertions](../../crates/loader/tests/relocation_validation.rs) |
| Report imports | The same delay-import PE gives two ordinary and three delayed rows. The static probe checks each import kind and its address-table RVA. Package execution below supplies binding evidence. [Probe](../../crates/loader/tests/probe_delay_imports.rs) |
| Bind and start a package | The original three-image executable and DLL chain checks zero unresolved imports, entry result 70, thread-local storage (TLS) initialization before entry and reverse detach order. [Assertions](../../crates/loader/tests/package_startup.rs) |
| Own static TLS per image | A compiler-built executable and two DLLs check three separate TLS indices and blocks, expected guest exits and closed handles. [Assertions](../../crates/loader/tests/guest_msvc_package_tls.rs) |
| Report a shutdown fault | An original fault-case package checks that shutdown retains completed TLS callbacks and reports the typed unmapped-address fault, subsequent DLL detach and the root exit value 42. [Assertions](../../crates/loader/tests/guest_package_tls_detach_failure.rs) |

Package tests verify the listed startup and shutdown behavior. An aggregate
native-code byte count from a package run cannot attribute native lowering to
an individual guest instruction.

### Reproduce the map

```sh
export CARGO_BUILD_TARGET=aarch64-apple-darwin
cargo test --locked -p xenora-loader --no-fail-fast \
  --test x86_integer --test x86_vector --test x86_float --test x86_avx2 \
  --test x86_cmpxchg_pair --test cpu_known_answers
cargo test --locked -p xenora-loader --no-fail-fast \
  --test pe_headers --test pe_validation --test probe_truncation --test probe_static \
  --test relocation_validation --test probe_delay_imports --test package_startup \
  --test guest_msvc_package_tls --test guest_package_tls_detach_failure
```

On native ARM64 with macOS 27.2.1 and Rust 1.100.0, the CPU selection at
`89fc8bd6` passed 121 tests and failed 2, with none ignored. The vector
alignment and reference comparison tests passed. The failures were
`rex_w_changes_no_form_that_ignores_it` and
`unsupported_vector_encodings_are_rejected`, tracked in
[#1790](https://github.com/ranveersoni98/Xenora/issues/1790).
The PE selection passed all 94 tests with none ignored.

## What counts as a CPU test

A CPU test is any test target that `cargo test --locked --workspace` builds with
default features. Targets that need a Metal device are either behind the
`gpu-tests` feature (`xenora-metal`, `xenora-loader`, `xenora-ffi`) or marked
`#[ignore = "requires a native Metal device ..."]` (for example
`tests/validation/known_answers.rs`), so the default run does not execute them.
`scripts/test-gpu.sh` runs them. The selection uses Cargo's own target list, so
it never decides by file name which tests are CPU tests.

One exception: two `xenora-ffi` library tests
(`test_resource_management_lifecycle_and_validation` and
`test_deferred_resource_retirement_waits_for_in_flight`) call
`xenora_session_create_texture`. When a Metal device is available, that
function creates one and uploads a texture; when none is available, it
continues without one. So on a Mac these default tests do touch Metal, and they
are not GPU verification. The selection keeps them because the full gate runs
them.

## Usage

```sh
scripts/cpu-tests.sh --list         # every default-feature test target, sorted
scripts/cpu-tests.sh --shard 2/3    # run shard 2 of 3
scripts/cpu-tests.sh --check 3      # show that 3 shards cover every target once
```

Targets are sorted by package, kind and name. Shard K of N takes each target
whose zero-based index i satisfies i mod N = K - 1. Shard 1 also runs the
workspace doctests. A new target joins a shard without any edit to the script.
The script exits 1 when any selected target fails or when Cargo cannot build the
workspace. Partial target lists never run. It exits 2 on bad arguments.
It uses at most four Cargo build jobs unless `CARGO_BUILD_JOBS` says otherwise.

## Measurements

Host: Apple M4 (10 cores), macOS on ARM64, `cargo 1.100.0`, target
`aarch64-apple-darwin`, debug test profile, main at `d7f7d58`. All runs used a
warm build unless noted. These are single-host samples, not benchmarks.

Full gate, `cargo test --locked --workspace`, three runs: 40.47 s, 39.99 s and
40.12 s wall time. It ran 82 test targets plus doctests (92 `test result` lines):
681 passed, 0 failed, 34 ignored.

Running each target alone through `cargo test -p <package> <selector>` adds up
to 79.5 s, because every invocation pays Cargo start-up. The five most expensive
targets, one sample each:

| Target | Wall time | Passed / ignored |
| --- | --- | --- |
| `xenora-loader --test runtime_services` | 19.13 s | 23 / 0 |
| `xenora-loader --test cpu_known_answers` | 8.18 s | 42 / 5 |
| `xenora-loader --test probe_delay_imports` | 3.53 s | 8 / 0 |
| `xenora-loader --test probe_truncation` | 3.32 s | 1 / 0 |
| `xenora-ffi --lib` | 2.16 s | 18 / 0 |

`runtime_services` alone is about a quarter of the summed cost. Any shard that
contains it takes at least about 19 s. The next step for a faster gate is
profiling that target, not finer sharding.

Shard runs, one sample each, sequential on the same host:

| Selection | Wall time per shard | Passed | Failed | Ignored | Result lines |
| --- | --- | --- | --- | --- | --- |
| 2 shards | 37.98 s, 4.55 s | 360 + 321 = 681 | 0 | 21 + 13 = 34 | 51 + 41 = 92 |
| 3 shards | 6.54 s, 29.55 s, 6.27 s | 160 + 282 + 239 = 681 | 0 | 9 + 12 + 13 = 34 | 38 + 27 + 27 = 92 |

For both shard counts, the union of the shards matches the full gate exactly
in passed, failed, ignored and result-line counts. Round-robin by name does
not balance cost: with one dominant target, parallel shards finish no sooner
than the shard that holds it. Running the shards one after another costs more
than the full gate, because each target pays Cargo start-up.

## Verification of the script

- `--check N` for N = 1 to 4 reports that all 82 targets are covered once.
- `--check 3` fails when the selection expression is changed to skip a
  residue or to repeat a target.
- `--list` exits 1 with an error when a crate fails to compile, instead of
  printing a shortened list.
- Bad arguments (`--shard 0/2`, `--shard 3/2`, `--check x`) exit 2.

## Limitations

- Timings come from one machine and few samples. Re-measure before using them
  for decisions.
- Shard membership changes when targets are added or renamed. Shards from two
  different commits are not comparable.
- The former `experiments/x1` workspace was outside this selection and has
  been retired. Its byte-built images remain in `fixtures/pe/x1-legacy/` and
  are verified by the production parser test and CI generator checks; see
  [X1 retirement](x1-retirement.md).
