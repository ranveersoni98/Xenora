#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later

"""Report current bindings for a frozen wanted-import CSV from a saved snapshot.

This tool is deliberately offline: it reads a registry snapshot captured at the
revision under review and a wanted-import list such as the static audit's
`missing_imports.csv`. It groups exact binding statuses by the audit's startup
clusters so a triage page can be checked against current code. It does not
execute a guest, run Cargo, or claim hardware or game compatibility.
"""

import argparse
import csv
import hashlib
import io
import json
from pathlib import Path
import sys

from runtime_inventory import (
    MAX_WANTED_BYTES,
    WANTED_STATUSES,
    InventoryError,
    code,
    first_unique,
    match_wanted,
    normalized_key,
    normalized_ordinal,
    parse_snapshot,
    read_bounded,
    read_wanted,
    service_key,
)

ROOT = Path(__file__).resolve().parents[2]


def read_clusters(path):
    """Map normalized wanted keys to the audit's startup cluster labels."""
    data = read_bounded(path, MAX_WANTED_BYTES, "wanted-imports input")
    text = data.decode("utf-8-sig")
    clusters = {}
    try:
        reader = csv.DictReader(io.StringIO(text, newline=""), strict=True)
        if not reader.fieldnames or len(reader.fieldnames) != len(set(reader.fieldnames)):
            raise InventoryError(f"{path}: expected a unique CSV header row")
        if not {"module", "symbol_or_ordinal"} <= set(reader.fieldnames):
            raise InventoryError(f"{path}: expected probe CSV columns module and symbol_or_ordinal")
        for number, row in enumerate(reader, 2):
            if None in row or row.get("module") is None or row.get("symbol_or_ordinal") is None:
                raise InventoryError(f"{path}:{number}: row does not match the header")
            kind = row.get("import_kind") or "name"
            if kind not in {"name", "ordinal"}:
                raise InventoryError(f"{path}:{number}: import_kind must be name or ordinal")
            symbol = (
                normalized_ordinal(row["symbol_or_ordinal"], f"{path}:{number}")
                if kind == "ordinal"
                else row["symbol_or_ordinal"]
            )
            key = normalized_key(row["module"], kind, symbol)
            cluster = (row.get("startup_cluster") or "").strip() or "unclassified"
            if key in clusters and clusters[key] != cluster:
                raise InventoryError(f"{path}:{number}: conflicting clusters for one import")
            clusters[key] = cluster
    except (csv.Error, UnicodeDecodeError) as error:
        raise InventoryError(f"{path}: invalid wanted CSV: {error}") from error
    return clusters


def build_report(snapshot_path, wanted_path):
    snapshot_data = read_bounded(snapshot_path, 16 * 1024 * 1024, "live registry snapshot")
    snapshot = parse_snapshot(snapshot_data)
    wanted = read_wanted(wanted_path)
    services = first_unique(snapshot["services"], service_key)
    keys = first_unique(snapshot["keys"], service_key)
    matched = match_wanted(wanted, services, keys)
    clusters = read_clusters(wanted_path)

    grouped = {}
    for row in matched["matches"]:
        key = normalized_key(row["library"], row["kind"], row["symbol"])
        name = clusters.get(key, "unclassified")
        group = grouped.setdefault(
            name,
            {
                **{status: 0 for status in WANTED_STATUSES},
                "cluster": name,
                "total": 0,
                "missing_imports": [],
                "partial_imports": [],
            },
        )
        group["total"] += 1
        group[row["status"]] += 1
        label = f"{row['library']}!{row['symbol']} ({row['kind']})"
        if row["status"] == "missing":
            group["missing_imports"].append(label)
        elif row["status"] == "partial":
            group["partial_imports"].append(label)

    report = {
        "schema": 1,
        "snapshot_sha256": hashlib.sha256(snapshot_data).hexdigest(),
        "wanted_sha256": hashlib.sha256(
            json.dumps(
                sorted(
                    [
                        [row["library"], row["kind"], row["symbol"]]
                        for row in wanted["entries"]
                    ]
                ),
                ensure_ascii=True,
                separators=(",", ":"),
            ).encode("utf-8")
        ).hexdigest(),
        "distinct_imports": matched["distinct_imports"],
        "status_counts": matched["status_counts"],
        "clusters": [grouped[name] for name in sorted(grouped)],
    }
    return report


def render_markdown(report):
    counts = " / ".join(str(report["status_counts"][status]) for status in WANTED_STATUSES)
    lines = [
        "# Current bindings for the wanted import set",
        "",
        f"{report['distinct_imports']} distinct imports. Counts are "
        f"implemented / partial / stub / missing: {counts}.",
        "",
        f"- Snapshot SHA-256: `{report['snapshot_sha256']}`",
        f"- Wanted set SHA-256: `{report['wanted_sha256']}`",
        "",
        "This is offline registry state at the snapshot revision. It is not guest "
        "execution, hardware evidence or a claim that a static capture is current.",
        "",
        "| Cluster | Imports | Implemented | Partial | Stub | Missing |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for row in report["clusters"]:
        lines.append(
            f"| {row['cluster']} | {row['total']} | {row['implemented']} | "
            f"{row['partial']} | {row['stub']} | {row['missing']} |"
        )
    lines.extend(["", "## Missing by cluster", ""])
    for row in report["clusters"]:
        lines.extend([f"### {row['cluster']}", ""])
        if row["missing_imports"]:
            lines.extend(f"- {code(name)}" for name in row["missing_imports"])
        else:
            lines.append("None in this snapshot.")
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True, help="saved live registry snapshot")
    parser.add_argument("--wanted", type=Path, required=True, help="probe imports.csv or missing_imports.csv")
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    args = parser.parse_args(argv)
    try:
        report = build_report(args.snapshot, args.wanted)
    except (InventoryError, OSError, ValueError) as error:
        print(f"import reprobe: {error}", file=sys.stderr)
        return 2
    if args.format == "markdown":
        sys.stdout.write(render_markdown(report))
    else:
        print(json.dumps(report, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
