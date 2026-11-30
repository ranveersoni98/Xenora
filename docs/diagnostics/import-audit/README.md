# Static import audit

`diagnostics/probe/import-audit/` holds a set of **static** observations of a
user-supplied x86-64 PE candidate. The artifacts are generated outside the
repository because the candidate is local input, not a Xenora fixture. They are
therefore ignored by Git and are not reproduced in a clean checkout. This page
explains what they mean and how to check them; the
[gap triage](gap-triage.md) turns the frozen counts into a work list without
claiming current binding state.

## Evidence boundary

- The probe inspects PE bytes only. It does not start the candidate, exercise a
  runtime service, compare against Windows or Xbox hardware, or produce a game
  compatibility result.
- `candidate_static_report.json` and its Markdown mirror describe one specific
  file, identified only by its SHA-256 and size. The digest is an identity
  label, not authorization or proof of provenance.
- "Unresolved" and "unsupported" describe the state at capture time. Other
  commits may already bind the same imports; use the
  [live runtime inventory](../../runtime/inventory.md) and the
  [import-binding comparison](../../../scripts/compat/README.md#compare-wanted-import-bindings)
  to establish current status before claiming a gap.
- Static import order is not call order. Priority numbers are a triage
  convention for shared prerequisites, not an execution trace.
- No Microsoft redistributable, console SDK, protected content or proprietary
  documentation is used here. Unknown console APIs remain unknown.

## Artifacts

| File | Contents |
| --- | --- |
| `candidate_static_report.json` | Machine-readable PE metadata, import and binding counts, and the first static decoder blocker. |
| `candidate_static_report.md` | Human-readable mirror of the JSON report, including sections, relocations and TLS callbacks. |
| `imports.csv` | One row per ordinary IAT slot: module, name or ordinal, RVA, registration state, alias, priority and startup cluster. |
| `missing_imports.csv` | The unregistered slots at capture time. It must agree exactly with the unregistered rows of `imports.csv`. |
| `runtime_gap_matrix.md` | Per-cluster totals derived from `imports.csv`. |
| `cpu_coverage.csv` | Per-instruction decoder observations for the two declared TLS callbacks and the entry path. |
| `x15_priority_backlog.md` | Short pointer from the import matrix to the per-import table. |
| `test_commands.txt` | Explicit statement that the report contains no execution or test-run evidence. |

There are eight files in that directory; the ninth path in the audit request,
this README, is the public interpretation layer added by this change.

## Validate the frozen artifacts

From a checkout that has the ignored diagnostic directory:

```sh
python3 scripts/audit/import_audit.py --audit-dir diagnostics/probe/import-audit
python3 scripts/audit/import_audit.py --audit-dir diagnostics/probe/import-audit --markdown
```

The validator checks that the CSV schemas and keys are well formed, that
`missing_imports.csv` is exactly the unregistered subset of `imports.csv`,
that the cluster matrix matches the per-import data, that the JSON summary
matches the computed counts, and that the first unsupported decoder row is the
same RVA the JSON report names. It does **not** read the candidate file and
does not check whether a gap is still open on the current revision.

A small committed fixture keeps the validator testable without local candidate
data:

```sh
python3 -m unittest tests.audit.test_import_audit
```

## Before implementing a gap

1. Re-derive current binding state from a live registry snapshot and the same
   wanted-import set. A source-code mention in the audit is not a binding.
2. Check issue comments and open pull requests for the exact import and its
   family; claim a free slice before editing, as described in
   [agent tasks](../../coordination/agent-tasks.md).
3. Derive behavior from public documentation or a synthetic Xenora contract.
   Do not invent console-specific behavior for middleware with no public API.
4. Add an original guest witness, regenerate the inventory, and keep the
   evidence class explicit. Static availability alone is not verification.
