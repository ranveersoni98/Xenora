#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later

"""Validate the static Scarlett import-audit artifacts and print a triage summary.

The artifacts are PE-byte observations of a user-supplied candidate. This tool
checks only their internal agreement; it does not run the candidate, inspect
hardware or claim that any missing import is still missing at the current
revision. Use the live registry inventory comparison for current binding state.
"""

import argparse
import csv
import io
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_AUDIT_DIR = ROOT / "diagnostics/probe/import-audit"
MAX_FILE_BYTES = 8 * 1024 * 1024
MAX_ROWS = 10000

IMPORT_COLUMNS = {
    "module",
    "symbol_or_ordinal",
    "iat_rva",
    "import_table",
    "category",
    "registered_binding",
    "implementation_status",
    "is_alias",
    "canonical_module",
    "startup_priority",
    "startup_cluster",
    "trusted_runner_binding",
    "import_kind",
}
MISSING_COLUMNS = {"module", "symbol_or_ordinal", "iat_rva", "import_kind"}
COVERAGE_COLUMNS = {
    "rva",
    "va",
    "bytes",
    "mnemonic",
    "dbt_supported",
    "interp_supported",
    "notes",
}
EXPECTED_FILES = (
    "candidate_static_report.json",
    "candidate_static_report.md",
    "cpu_coverage.csv",
    "imports.csv",
    "missing_imports.csv",
    "runtime_gap_matrix.md",
    "test_commands.txt",
    "x15_priority_backlog.md",
)
OWNED_RUNTIME_CLUSTER = "C/C++ runtime and module initialization"


class AuditError(Exception):
    """A committed audit artifact is missing, malformed or internally inconsistent."""


def read_text(path):
    try:
        data = path.read_bytes()
    except OSError as error:
        raise AuditError(f"{path.name}: cannot read file: {error}") from error
    if len(data) > MAX_FILE_BYTES:
        raise AuditError(f"{path.name}: input exceeds {MAX_FILE_BYTES} bytes")
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise AuditError(f"{path.name}: not UTF-8: {error}") from error


def read_csv(path, required_columns):
    text = read_text(path)
    try:
        reader = csv.DictReader(io.StringIO(text, newline=""), strict=True)
    except csv.Error as error:
        raise AuditError(f"{path.name}: invalid CSV: {error}") from error
    fields = set(reader.fieldnames or ())
    if fields != required_columns:
        raise AuditError(
            f"{path.name}: expected columns {sorted(required_columns)}, found {sorted(fields)}"
        )
    rows = []
    for number, row in enumerate(reader, 2):
        if len(rows) >= MAX_ROWS:
            raise AuditError(f"{path.name}: more than {MAX_ROWS} rows")
        if None in row or any(value is None for value in row.values()):
            raise AuditError(f"{path.name}:{number}: row does not match the header")
        rows.append(row)
    if not rows:
        raise AuditError(f"{path.name}: no data rows")
    return rows


def identity(row):
    return (row["module"].lower(), row["import_kind"], row["symbol_or_ordinal"])


def unique_rows(rows, path):
    seen = {}
    for number, row in enumerate(rows, 2):
        key = identity(row)
        if key in seen:
            raise AuditError(f"{path.name}:{number}: duplicate import {key[0]}!{key[2]}")
        seen[key] = row
    return seen


def parse_bool(value, where):
    if value not in {"true", "false"}:
        raise AuditError(f"{where}: expected true or false, found {value!r}")
    return value == "true"


def validate(audit_dir=DEFAULT_AUDIT_DIR):
    """Return a derived summary after checking every artifact for agreement."""
    audit_dir = Path(audit_dir)
    missing_files = [name for name in EXPECTED_FILES if not (audit_dir / name).is_file()]
    if missing_files:
        raise AuditError(f"missing audit artifacts: {', '.join(missing_files)}")

    imports_rows = read_csv(audit_dir / "imports.csv", IMPORT_COLUMNS)
    missing_rows = read_csv(audit_dir / "missing_imports.csv", MISSING_COLUMNS)
    coverage_rows = read_csv(audit_dir / "cpu_coverage.csv", COVERAGE_COLUMNS)
    imports = unique_rows(imports_rows, audit_dir / "imports.csv")
    missing = unique_rows(missing_rows, audit_dir / "missing_imports.csv")

    for number, row in enumerate(imports_rows, 2):
        where = f"imports.csv:{number}"
        if row["import_table"] not in {"ordinary", "delayed"}:
            raise AuditError(f"{where}: unexpected import_table {row['import_table']!r}")
        if row["import_kind"] not in {"name", "ordinal"}:
            raise AuditError(f"{where}: unexpected import_kind {row['import_kind']!r}")
        parse_bool(row["registered_binding"], f"{where}.registered_binding")
        parse_bool(row["is_alias"], f"{where}.is_alias")
        parse_bool(row["trusted_runner_binding"], f"{where}.trusted_runner_binding")
        if row["implementation_status"] not in {
            "implemented",
            "partial",
            "stub",
            "missing",
            "unsupported",
        }:
            raise AuditError(f"{where}: unexpected implementation_status")
        try:
            int(row["startup_priority"], 10)
        except ValueError as error:
            raise AuditError(f"{where}: startup_priority is not an integer") from error

    derived_missing = {
        identity(row) for row in imports_rows if row["registered_binding"] == "false"
    }
    if derived_missing != set(missing):
        only_imports = sorted(derived_missing - set(missing))
        only_missing = sorted(set(missing) - derived_missing)
        raise AuditError(
            "missing_imports.csv disagrees with unregistered imports.csv rows "
            f"(imports only: {len(only_imports)}, missing only: {len(only_missing)})"
        )

    for number, row in enumerate(missing_rows, 2):
        source = imports.get(identity(row))
        if source is None:
            raise AuditError(f"missing_imports.csv:{number}: import is absent from imports.csv")
        if source["iat_rva"] != row["iat_rva"]:
            raise AuditError(f"missing_imports.csv:{number}: IAT RVA disagrees with imports.csv")
        if source["implementation_status"] not in {"missing", "unsupported"}:
            raise AuditError(f"missing_imports.csv:{number}: status is not missing or unsupported")

    cluster_totals = {}
    cluster_missing = {}
    statuses = {}
    for row in imports_rows:
        cluster = row["startup_cluster"]
        cluster_totals[cluster] = cluster_totals.get(cluster, 0) + 1
        status = row["implementation_status"]
        statuses[status] = statuses.get(status, 0) + 1
        if identity(row) in derived_missing:
            cluster_missing[cluster] = cluster_missing.get(cluster, 0) + 1

    matrix = read_text(audit_dir / "runtime_gap_matrix.md")
    matrix_rows = re.findall(r"^\|\s*(\d+)\s*\|\s*([^|]+?)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|$", matrix, re.M)
    if len(matrix_rows) != len(cluster_totals):
        raise AuditError(
            f"runtime_gap_matrix.md: expected {len(cluster_totals)} priority rows, "
            f"found {len(matrix_rows)}"
        )
    for priority, cluster, slots, unresolved in matrix_rows:
        name = cluster.strip()
        if name not in cluster_totals:
            raise AuditError(f"runtime_gap_matrix.md: unknown cluster {name!r}")
        if int(slots) != cluster_totals[name]:
            raise AuditError(f"runtime_gap_matrix.md: wrong slot count for {name!r}")
        if int(unresolved) != cluster_missing.get(name, 0):
            raise AuditError(f"runtime_gap_matrix.md: wrong unresolved count for {name!r}")

    try:
        report = json.loads(read_text(audit_dir / "candidate_static_report.json"))
    except ValueError as error:
        raise AuditError(f"candidate_static_report.json: invalid JSON: {error}") from error
    json_expectations = {
        "total_imports": len(imports_rows),
        "imported_dlls_count": len({row["module"].lower() for row in imports_rows}),
        "unresolved_imports": len(missing_rows),
        "distinct_import_keys": len(imports),
        "implemented_slots": statuses.get("implemented", 0),
        "partial_slots": statuses.get("partial", 0),
        "stub_slots": statuses.get("stub", 0),
        "recognized_unsupported_slots": statuses.get("unsupported", 0),
        "missing_handler_slots": statuses.get("missing", 0),
    }
    for field, expected in json_expectations.items():
        if report.get(field) != expected:
            raise AuditError(
                f"candidate_static_report.json: {field} is {report.get(field)!r}, expected {expected}"
            )

    blocked = [
        row
        for row in coverage_rows
        if row["dbt_supported"] == "false" or row["interp_supported"] == "false"
    ]
    if not blocked:
        raise AuditError("cpu_coverage.csv: no unsupported instruction row")
    first_blocker = blocked[0]["rva"].lower()
    if first_blocker != report.get("first_unsupported_dbt_rva", "").lower():
        raise AuditError(
            "cpu_coverage.csv: first unsupported RVA disagrees with "
            "candidate_static_report.json"
        )

    triage = []
    for cluster in sorted(cluster_totals, key=lambda name: (cluster_missing.get(name, 0) == 0, name)):
        unresolved = cluster_missing.get(cluster, 0)
        triage.append(
            {
                "cluster": cluster,
                "slots": cluster_totals[cluster],
                "unresolved": unresolved,
                "registration_state": (
                    "owned runtime family"
                    if cluster == OWNED_RUNTIME_CLUSTER
                    else "not claimed by this audit"
                ),
            }
        )
    return {
        "artifacts": len(EXPECTED_FILES),
        "import_slots": len(imports_rows),
        "dlls": json_expectations["imported_dlls_count"],
        "unresolved": len(missing_rows),
        "unsupported": statuses.get("unsupported", 0),
        "coverage_rows": len(coverage_rows),
        "coverage_unsupported": len(blocked),
        "first_blocker": first_blocker,
        "candidate_sha256": report.get("sha256"),
        "triage": triage,
    }


def plural(count, word):
    return f"{count} {word}" if count == 1 else f"{count} {word}s"


def render_markdown(summary):
    lines = [
        "# Static import audit validation",
        "",
        f"Validated {plural(summary['artifacts'], 'artifact')}: "
        f"{plural(summary['import_slots'], 'import slot')} "
        f"across {plural(summary['dlls'], 'DLL')}, "
        f"{plural(summary['unresolved'], 'unresolved slot')} "
        f"({summary['unsupported']} explicitly unsupported).",
        "",
        f"Coverage rows: {summary['coverage_rows']} ({summary['coverage_unsupported']} unsupported). "
        f"First blocker: `{summary['first_blocker']}`.",
        "",
        "This is artifact agreement only. No candidate execution, hardware result or current "
        "binding state is implied.",
        "",
        "| Cluster | Slots | Unresolved | Registration state |",
        "| --- | ---: | ---: | --- |",
    ]
    for row in summary["triage"]:
        lines.append(
            f"| {row['cluster']} | {row['slots']} | {row['unresolved']} | "
            f"{row['registration_state']} |"
        )
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audit-dir", type=Path, default=DEFAULT_AUDIT_DIR)
    parser.add_argument("--json", action="store_true", help="print the derived summary as JSON")
    parser.add_argument("--markdown", action="store_true", help="print a Markdown triage summary")
    args = parser.parse_args(argv)
    try:
        summary = validate(args.audit_dir)
    except AuditError as error:
        print(f"import audit: {error}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps(summary, indent=2, sort_keys=True))
    elif args.markdown:
        sys.stdout.write(render_markdown(summary))
    else:
        print(
            f"import audit: ok ({summary['import_slots']} imports, "
            f"{summary['unresolved']} unresolved, {summary['coverage_rows']} coverage rows)"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
