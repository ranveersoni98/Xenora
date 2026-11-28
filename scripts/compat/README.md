# Application fixture runner

This runner selects existing original Xenora fixture tests and saves their
host command outcomes. It does not accept external executables. Run on native
Apple Silicon macOS with the Rust target `aarch64-apple-darwin` and the native
toolchains required by the selected tests. The fixture descriptions and build
requirements are in [the fixture guide](../../tests/compat_fixtures/README.md).

```sh
python3 scripts/compat/runner.py list
python3 scripts/compat/runner.py run --suite c
python3 scripts/compat/runner.py run guest_cpp_path --timeout 300
python3 scripts/compat/runner.py report artifacts/compat/RESULT.json
python3 scripts/compat/runner.py report artifacts/compat/RESULT.json --format markdown
python3 scripts/compat/runner.py compare artifacts/compat/BASE.json artifacts/compat/HEAD.json
```

Runs are sequential. The runner first compiles the host test harness with
`cargo test --no-run`, then runs the fixture test only if that succeeds. The
host-build stage does not compile the guest fixture. The timeout applies to
each stage separately. A timed-out command and its process group are killed.
Output is retained up to 32 KiB per stream; longer output keeps the beginning
and end and sets a truncation flag. Markdown summaries omit captured output.
JSON reports contain
the command, host status, exit code, output, elapsed time, host and Rust
versions, commit and worktree status. Review reports before sharing: compiler
and test output may contain local paths. Results default to the ignored
`artifacts/compat/` directory.

Each selected Cargo target builds its guest fixtures and checks them in the
fixture command. A pass means that target's assertions passed, including its
negative controls. A failure there does not identify whether the guest build, image load, guest
execution or another assertion failed. The runner does not yet report separate
guest stdout, framebuffer or audio evidence, classify guest faults, enforce a
guest memory limit, or count initialized or completed applications. The
fixture tests have their own guest execution bounds. The runner's host deadline
is not a guest instruction budget. Existing fixture build paths may collide
with other runs in the same checkout, so do not run them concurrently.

`run` returns 0 only if all selected commands pass and 1 if any do not.
`compare` returns 1 when a previously passing stage regresses, 0 when no such
regression occurs, and 2 for invalid or incompatible reports. A status
comparison is not a performance benchmark or evidence of Xbox execution.

## Compare wanted-import bindings

Capture the live registry snapshot at each revision. Run the following in a
checkout with its native ARM64 toolchain and save the result as either the
baseline or candidate snapshot.

```sh
mkdir -p artifacts/compat
cargo run --locked --quiet -p xenora-loader --example runtime_inventory \
  > artifacts/compat/candidate.registry.json
```

Compare both saved snapshots against the same wanted CSV. The command accepts
ordinary probe `imports.csv` and `missing_imports.csv`, or an exact list with
`library,symbol,kind` columns. Use `ordinal` in the `kind` column for numeric
imports. Symbol names retain their spelling and case. The output groups
counts by DLL and lists changed statuses, alias routes, canonical targets and
data-versus-callable bindings. Each report includes SHA-256 digests for the
two snapshot files and the exact wanted set. The wanted digest hashes compact
UTF-8 JSON without a trailing newline, with non-ASCII characters escaped.
The JSON is an array of unique `[library, kind, symbol]` triples sorted by
those fields. Library names are lowercase, and ordinals use `Ordinal#<number>`.
Equivalent accepted CSV inputs produce the same digest regardless of row
order, repeated imports, or category and import table metadata.

```sh
python3 scripts/audit/compare_import_bindings.py \
  --baseline artifacts/compat/baseline.registry.json \
  --candidate artifacts/compat/candidate.registry.json \
  --wanted artifacts/compat/wanted.csv --format markdown
```

JSON is the default output for automation. The command reads saved regular
files. It returns `0` for a completed comparison and `2` for invalid input,
including duplicate JSON members or binding keys and malformed CSV quoting.
The counts describe the selected registry bindings.
Use the fixture runner above to verify guest behavior.
