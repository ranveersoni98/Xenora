#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later

"""Roll a reprobe JSON report up by DLL instead of by startup cluster.

The input is produced by `scripts/audit/import_reprobe.py`. This tool only
regroups the names it already classifies as missing or partial; it does not
infer implemented names, semantics, ownership, compatibility or hardware
behavior from a DLL name. It is a work-distribution aid for offline audit data.
"""

import argparse
import hashlib
import html
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
MAX_REPORT_BYTES = 16 * 1024 * 1024
STATUSES = ("implemented", "partial", "stub", "missing")
SHA256 = re.compile(r"^[0-9a-f]{64}$")
REQUIRED_TOP = {
    "schema",
    "snapshot_sha256",
    "wanted_sha256",
    "distinct_imports",
    "status_counts",
    "clusters",
}
REQUIRED_CLUSTER = {
    "cluster",
    "implemented",
    "partial",
    "stub",
    "missing",
    "total",
    "missing_imports",
    "partial_imports",
}


class RollupError(ValueError):
    """The reprobe report is malformed or internally inconsistent."""


def read_report(path):
    try:
        data = path.read_bytes()
    except OSError as error:
        raise RollupError(f"{path}: cannot read reprobe report: {error}") from error
    if len(data) > MAX_REPORT_BYTES:
        raise RollupError(f"{path}: report exceeds {MAX_REPORT_BYTES} bytes")
    try:
        document = json.loads(data)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise RollupError(f"{path}: not valid JSON: {error}") from error
    if not isinstance(document, dict):
        raise RollupError(f"{path}: expected a JSON object")
    if type(document.get("schema")) is not int or document["schema"] != 1:
        raise RollupError(f"{path}: expected reprobe schema 1")
    absent = REQUIRED_TOP - set(document)
    if absent:
        raise RollupError(f"{path}: missing reprobe fields: {', '.join(sorted(absent))}")
    for name in ("snapshot_sha256", "wanted_sha256"):
        value = document[name]
        if not isinstance(value, str) or not SHA256.fullmatch(value):
            raise RollupError(f"{path}.{name}: expected 64 lowercase hexadecimal digits")
    if type(document["distinct_imports"]) is not int or document["distinct_imports"] < 0:
        raise RollupError(f"{path}.distinct_imports: expected a nonnegative integer")
    counts = document["status_counts"]
    if not isinstance(counts, dict) or set(counts) != set(STATUSES):
        raise RollupError(f"{path}.status_counts: expected {', '.join(STATUSES)}")
    for name in STATUSES:
        if type(counts[name]) is not int or counts[name] < 0:
            raise RollupError(f"{path}.status_counts.{name}: expected a nonnegative integer")
    if sum(counts[name] for name in STATUSES) != document["distinct_imports"]:
        raise RollupError(f"{path}: status counts do not sum to distinct_imports")
    if not isinstance(document["clusters"], list) or not document["clusters"]:
        raise RollupError(f"{path}.clusters: expected at least one cluster")
    return data, document


def check_count(value, where):
    if type(value) is not int or value < 0:
        raise RollupError(f"{where}: expected a nonnegative integer")
    return value


def parse_label(label, where):
    if not isinstance(label, str):
        raise RollupError(f"{where}: expected an import label string")
    library, separator, remainder = label.rpartition("!")
    if not separator or not library:
        raise RollupError(f"{where}: expected 'library!symbol (kind)'")
    symbol, separator, tail = remainder.rpartition(" (")
    if not separator or not tail.endswith(")") or tail[:-1] not in {"name", "ordinal"}:
        raise RollupError(f"{where}: expected a trailing (name) or (ordinal) kind")
    if not symbol:
        raise RollupError(f"{where}: empty symbol")
    return library.lower(), symbol, tail[:-1]


def build_rollup(data, document):
    modules = {}
    seen = {}
    cluster_totals = {status: 0 for status in STATUSES}
    enumerated = {"missing": 0, "partial": 0}

    for index, cluster in enumerate(document["clusters"]):
        where = f"clusters[{index}]"
        if not isinstance(cluster, dict) or REQUIRED_CLUSTER - set(cluster):
            raise RollupError(f"{where}: expected a reprobe cluster row")
        name = cluster["cluster"]
        if not isinstance(name, str) or not name:
            raise RollupError(f"{where}.cluster: expected a nonempty name")
        counts = {status: check_count(cluster[status], f"{where}.{status}") for status in STATUSES}
        total = check_count(cluster["total"], f"{where}.total")
        if sum(counts.values()) != total:
            raise RollupError(f"{where}: status counts do not sum to total")
        for status in STATUSES:
            cluster_totals[status] += counts[status]

        for status in ("missing", "partial"):
            field = f"{status}_imports"
            labels = cluster[field]
            if not isinstance(labels, list):
                raise RollupError(f"{where}.{field}: expected a list")
            if len(labels) != counts[status]:
                raise RollupError(
                    f"{where}.{field}: {len(labels)} labels, expected {counts[status]}"
                )
            enumerated[status] += len(labels)
            for label_index, label in enumerate(labels):
                label_where = f"{where}.{field}[{label_index}]"
                library, symbol, kind = parse_label(label, label_where)
                identity = (library, kind, symbol)
                if identity in seen:
                    raise RollupError(
                        f"{label_where}: {label} already listed as {seen[identity]}"
                    )
                seen[identity] = status
                group = modules.setdefault(
                    library,
                    {
                        "library": library,
                        "missing": [],
                        "partial": [],
                        "clusters": set(),
                    },
                )
                group[status].append(label)
                group["clusters"].add(name)

    for status in ("missing", "partial"):
        if enumerated[status] != document["status_counts"][status]:
            raise RollupError(
                f"reprobe report lists {enumerated[status]} {status} imports but "
                f"status_counts says {document['status_counts'][status]}"
            )
    for status in ("implemented", "stub"):
        if cluster_totals[status] != document["status_counts"][status]:
            raise RollupError(f"cluster {status} totals disagree with status_counts")

    rows = []
    for library in sorted(modules):
        group = modules[library]
        rows.append(
            {
                "library": library,
                "missing_count": len(group["missing"]),
                "partial_count": len(group["partial"]),
                "enumerated_count": len(group["missing"]) + len(group["partial"]),
                "missing": sorted(group["missing"]),
                "partial": sorted(group["partial"]),
                "clusters": sorted(group["clusters"]),
            }
        )

    return {
        "schema": 1,
        "report_sha256": hashlib.sha256(data).hexdigest(),
        "snapshot_sha256": document["snapshot_sha256"],
        "wanted_sha256": document["wanted_sha256"],
        "distinct_imports": document["distinct_imports"],
        "status_counts": dict(document["status_counts"]),
        "module_count": len(rows),
        "modules": rows,
        "scope": "missing and partial labels enumerated by the reprobe report",
    }


def cell(text):
    return html.escape(text, quote=False).replace("|", "&#124;")


def render_markdown(report):
    counts = report["status_counts"]
    lines = [
        "# Reprobe gaps by DLL",
        "",
        (
            f"Report SHA-256: `{report['report_sha256']}`. "
            f"{report['distinct_imports']} distinct imports across "
            f"{report['module_count']} enumerated DLLs."
        ),
        "",
        (
            f"Status totals: {counts['implemented']} implemented, "
            f"{counts['partial']} partial, {counts['stub']} stub and "
            f"{counts['missing']} missing. Only missing and partial labels are "
            "enumerated in the reprobe JSON, so implemented and stub DLLs do "
            "not appear here."
        ),
        "",
        "This regroups offline registry state. A DLL name is not an owner, a "
        "semantic contract, a compatibility result or hardware evidence. "
        "Check issue claims and public documentation before implementing any "
        "gap from this table.",
        "",
        "| DLL | Missing | Partial | Example enumerated name | Startup clusters |",
        "| --- | ---: | ---: | --- | --- |",
    ]
    for row in report["modules"]:
        example = row["missing"][0] if row["missing"] else row["partial"][0]
        lines.append(
            f"| {cell(row['library'])} | {row['missing_count']} | "
            f"{row['partial_count']} | {cell(example)} | "
            f"{cell(', '.join(row['clusters']))} |"
        )
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True, help="import_reprobe.py JSON output")
    parser.add_argument("--format", choices=("json", "markdown"), default="markdown")
    args = parser.parse_args(argv)
    try:
        data, document = read_report(args.report)
        report = build_rollup(data, document)
    except RollupError as error:
        print(f"import module rollup: {error}", file=sys.stderr)
        return 2
    if args.format == "json":
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        sys.stdout.write(render_markdown(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
