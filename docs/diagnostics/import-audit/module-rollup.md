# Reprobe gaps by DLL

`scripts/audit/import_module_rollup.py` regroups a
[reprobe report](reprobe.md) from startup clusters into DLL families. It is a
work-distribution aid for frozen static-audit data: it does not run Cargo,
resolve imports, execute a guest or infer what a DLL name means.

## Run the check

Generate a reprobe JSON report first, then roll it up:

```sh
cargo run --locked --quiet -p xenora-loader --example runtime_inventory \
  > artifacts/compat/candidate.registry.json

python3 scripts/audit/import_reprobe.py \
  --snapshot artifacts/compat/candidate.registry.json \
  --wanted diagnostics/probe/import-audit/imports.csv \
  --format json > artifacts/compat/candidate.reprobe.json

python3 scripts/audit/import_module_rollup.py \
  --report artifacts/compat/candidate.reprobe.json \
  --format markdown
```

`--format json` emits the same counts as structured data. The tool validates
that the report counts agree with its cluster rows and that every listed label
has the `library!symbol (kind)` shape. DLL names are grouped case-insensitively.

The committed fixture keeps the rollup testable without local candidate data:

```sh
python3 -m unittest tests.audit.test_import_module_rollup
```

## Scope of the rollup

The current reprobe JSON enumerates only missing and partial names. Therefore
the rollup lists only DLLs with at least one missing or partial import; a DLL
with only implemented or stub entries does not appear. It reports the full
status totals separately so readers can see what is not enumerated.

Each row gives the DLL, missing and partial counts, one example enumerated name
and the startup clusters that contributed names. It deliberately makes no
statement about:

- who owns the import family;
- whether the name has a public, documented contract;
- whether a DLL is Microsoft, Xbox-specific, middleware or research-only;
- runtime behavior, Windows parity, Xbox hardware or game compatibility.

Use issue comments and open pull requests to check claims before taking work.
A missing name in a frozen report is not proof of a current gap.

## Evidence boundary

The rollup is offline registry state derived from a static PE-byte import list.
The snapshot and wanted-set digests in the input identify the data used; they
are not authorization, provenance or execution evidence. Keep the candidate
file outside the repository and do not use it as an oracle.
