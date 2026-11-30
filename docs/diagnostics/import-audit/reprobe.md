# Re-probe the frozen import gaps

`scripts/audit/import_reprobe.py` answers one narrow question: given a saved
live runtime registry snapshot, what is the current binding state of a frozen
wanted-import CSV, grouped by the static audit's startup clusters?

It reads two files and writes a report. It does not run Cargo, start a guest,
read the candidate PE or contact a network service.

```sh
cargo run --locked --quiet -p xenora-loader --example runtime_inventory \
  > artifacts/compat/candidate.registry.json

python3 scripts/audit/import_reprobe.py \
  --snapshot artifacts/compat/candidate.registry.json \
  --wanted diagnostics/probe/import-audit/missing_imports.csv \
  --format markdown
```

The `--snapshot` input may be either the raw example output above or a generated
`docs/runtime/inventory.json` report from the same revision. For a report, the
tool rebuilds the canonical and alias key rows from its published services and
aliases; the typed detail is not needed for exact binding status. The snapshot
digest always covers the file as supplied, not the rebuilt intermediate.

The wanted CSV may be the probe's `imports.csv`, its `missing_imports.csv`, or
the documented simple `library,symbol,kind` form. When the probe's
`startup_cluster` column is present, rows are grouped by that cluster;
otherwise they appear under `unclassified`. Exact DLL names, name spellings and
ordinals are preserved and normalized by the same parser used for the runtime
inventory. Duplicate wanted identities are collapsed, as in the existing
inventory report.

JSON output contains the snapshot and wanted-set digests, exact
implemented/partial/stub/missing counts, and per-cluster lists of names that
are still missing or partial. Markdown output renders the same facts and the
missing names by cluster. A nonzero exit with a diagnostic means the snapshot
or wanted CSV was malformed; it is not a statement about guest behavior.

## Evidence boundary

This is offline registry state at the revision that produced the snapshot. It
does not prove that a service behaves correctly, that a real guest calls it, or
that anything was compared with Windows, Xbox hardware or a commercial title.
Use original guests and the normal verification commands for behavior claims.

The tests build their own small snapshots and published report shapes, and
cover exact aliases, cluster grouping, conflicting metadata and malformed
inputs:

```sh
python3 -m unittest tests.audit.test_import_reprobe
```
