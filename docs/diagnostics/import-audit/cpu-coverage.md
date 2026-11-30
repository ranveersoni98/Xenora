# Static CPU-coverage triage

`diagnostics/probe/import-audit/cpu_coverage.csv` is an ignored, frozen set of
sampled x86-64 decode observations from one user-supplied PE candidate. It was
recorded while inspecting PE bytes, before any guest execution. This page
explains how to reproduce its internal checks and how to hand the observed
blockers to the right owners without turning a static note into a compatibility
claim.

## Run the check

From a checkout that contains the ignored diagnostic directory:

```sh
python3 scripts/audit/cpu_coverage_audit.py \
  --coverage diagnostics/probe/import-audit/cpu_coverage.csv \
  --summary diagnostics/probe/import-audit/candidate_static_report.json \
  --format markdown
```

Omit `--summary` to derive the same groups without a candidate JSON report. Use
`--format json` for machine-readable counts. The tool rejects malformed address
or byte fields, duplicate RVAs, non-boolean support flags, and a summary whose
recognized count or first blocker disagrees with the CSV.

The committed fixture makes the tool testable in a clean checkout:

```sh
python3 -m unittest tests.audit.test_cpu_coverage_audit
```

## What the derived report means

The tool reports three different measures that must not be conflated:

- **Supported slots** are rows whose `dbt_supported` and `interp_supported`
  fields are both `true` in the frozen CSV.
- **Unsupported slots** are rows where either field is `false`. At the captured
  revision there were 32 of 4096 samples. This is a property of the artifact,
  not a measurement of the current interpreter or ARM64 dynamic binary
  translator.
- **Recognized unsupported slots** are rows that exactly match the report's
  two-byte `0f 01` marker. At the captured revision that count was one. The
  other unsupported rows remain grouped by the mnemonic text the probe wrote.

The "first blocker" is the first unsupported DBT row in CSV traversal order,
not the numerically lowest RVA. That matches the frozen report convention. The
first blocker at capture was RVA `0x055e9e92`, recorded as `0f 01` with the note
`unsupported two-byte opcode`.

Classification labels are deliberately derived from the CSV fields:
`recognized-two-byte-opcode`, `explicit-breakpoint-mnemonic`,
`unclassified-single-byte-opcode`, and `other-observed-mnemonic`. They are a
hand-off aid, not a fresh decode, an instruction-semantics decision, or a claim
that each label is the only possible interpretation of those bytes.

## Triage

1. Re-run the command against the artifact you actually have and record its CSV
   digest. Do not copy the counts from an older conversation.
2. Give the recognized two-byte marker to the CPU ISA owner for a decision about
   the exact opcode and a synthetic guest witness. The static label alone does
   not establish which privileged or system instruction the bytes encode.
3. Treat the 16 `int3` rows and 15 `opcode_0xNN` rows as separate observed
   groups. They may be deliberate breakpoints, alignment or data bytes, or
   unsupported encodings; the artifact does not decide between them.
4. Check current decoder and interpreter status before filing implementation
   work. A frozen unsupported row may already be supported on the current
   revision, or may never be reachable on the sampled path.
5. Keep the candidate file out of the repository. Never use it as an oracle or
   compare it with protected content.

## Evidence boundary

- No candidate execution, Windows comparison, Xbox hardware access or game
  compatibility is implied.
- The candidate SHA-256 is an identity label for the local input, not proof of
  provenance or authorization.
- Static import order and sample order are not call order. A blocker in a
  sampled path is not proof that execution reaches it.
- This checker complements, but does not replace, the import artifact validator,
  live runtime inventory comparison, synthetic guest tests and independent
  validation.
