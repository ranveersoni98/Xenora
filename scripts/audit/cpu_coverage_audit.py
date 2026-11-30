#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later

"""Summarize and check a frozen static CPU-coverage observation.

The input is the ignored `diagnostics/probe/import-audit/cpu_coverage.csv`
artifact: rows recorded while inspecting PE bytes from one user-supplied
candidate. This tool checks the CSV's internal shape, derives the unsupported
slot groups, and optionally compares its first blocker with the matching static
JSON summary. It does not decode new bytes, run a guest, call a service or make
hardware, Windows, Xbox or game-compatibility claims.
"""

import argparse
import csv
import hashlib
import io
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
MAX_FILE_BYTES = 8 * 1024 * 1024
MAX_ROWS = 100_000
MAX_TEXT_LEN = 512
COLUMNS = {
    "rva",
    "va",
    "bytes",
    "mnemonic",
    "dbt_supported",
    "interp_supported",
    "notes",
}
HEX_BYTES = re.compile(r"^[0-9a-fA-F]{2}(?: [0-9a-fA-F]{2})*$")
HEX_VALUE = re.compile(r"^0x[0-9a-fA-F]+$")
SHA256 = re.compile(r"^[0-9a-f]{64}$")

# Labels for rows the frozen report itself marks unsupported. They describe the
# captured CSV fields, not a fresh decode or an architecture specification.
RECOGNIZED_BYTES = "0f 01"
RECOGNIZED_MNEMONIC = "0f_01"
RECOGNIZED_NOTES = "unsupported two-byte opcode"
CLASSIFICATIONS = (
    "recognized-two-byte-opcode",
    "explicit-breakpoint-mnemonic",
    "unclassified-single-byte-opcode",
    "other-observed-mnemonic",
)


class CoverageError(ValueError):
    """The coverage CSV or static summary is malformed or internally inconsistent."""


def read_bounded(path, description):
    try:
        data = path.read_bytes()
    except OSError as error:
        raise CoverageError(f"{path}: cannot read {description}: {error}") from error
    if len(data) > MAX_FILE_BYTES:
        raise CoverageError(f"{path}: {description} exceeds {MAX_FILE_BYTES} bytes")
    return data


def printable(value, where, allow_empty=False):
    if not isinstance(value, str) or len(value) > MAX_TEXT_LEN:
        raise CoverageError(f"{where}: expected printable ASCII of at most {MAX_TEXT_LEN} bytes")
    if not allow_empty and not value:
        raise CoverageError(f"{where}: expected a nonempty value")
    if any(not (0x20 <= ord(character) <= 0x7E) for character in value):
        raise CoverageError(f"{where}: expected printable ASCII")
    return value


def hex_value(value, where, limit):
    if not isinstance(value, str) or not HEX_VALUE.fullmatch(value):
        raise CoverageError(f"{where}: expected a 0x-prefixed hexadecimal value")
    number = int(value[2:], 16)
    if number > limit:
        raise CoverageError(f"{where}: value is outside the recorded address range")
    return number


def parse_bool(value, where):
    if value not in {"true", "false"}:
        raise CoverageError(f"{where}: expected true or false, found {value!r}")
    return value == "true"


def read_rows(path):
    data = read_bounded(path, "CPU coverage CSV")
    try:
        text = data.decode("utf-8-sig")
    except UnicodeDecodeError as error:
        raise CoverageError(f"{path}: not UTF-8: {error}") from error
    try:
        reader = csv.DictReader(io.StringIO(text, newline=""), strict=True)
        fields = reader.fieldnames or []
        if len(fields) != len(set(fields)) or set(fields) != COLUMNS:
            raise CoverageError(
                f"{path}: expected columns {sorted(COLUMNS)}, found {sorted(set(fields))}"
            )
        rows = []
        seen_rva = {}
        for number, raw in enumerate(reader, 2):
            if len(rows) >= MAX_ROWS:
                raise CoverageError(f"{path}: more than {MAX_ROWS} rows")
            if None in raw or any(value is None for value in raw.values()):
                raise CoverageError(f"{path}:{number}: row does not match the header")
            where = f"{path}:{number}"
            rva = hex_value(raw["rva"], f"{where}.rva", 0xFFFFFFFF)
            hex_value(raw["va"], f"{where}.va", 0xFFFFFFFFFFFFFFFF)
            if rva in seen_rva:
                raise CoverageError(f"{where}: duplicate RVA {raw['rva']} already seen at line {seen_rva[rva]}")
            seen_rva[rva] = number
            byte_text = printable(raw["bytes"], f"{where}.bytes")
            if not HEX_BYTES.fullmatch(byte_text):
                raise CoverageError(f"{where}.bytes: expected space-separated hexadecimal byte pairs")
            rows.append(
                {
                    "line": number,
                    "rva": raw["rva"],
                    "rva_value": rva,
                    "va": printable(raw["va"], f"{where}.va"),
                    "bytes": byte_text.lower(),
                    "mnemonic": printable(raw["mnemonic"], f"{where}.mnemonic"),
                    "dbt_supported": parse_bool(raw["dbt_supported"], f"{where}.dbt_supported"),
                    "interp_supported": parse_bool(
                        raw["interp_supported"], f"{where}.interp_supported"
                    ),
                    "notes": printable(raw["notes"], f"{where}.notes", allow_empty=True),
                }
            )
    except csv.Error as error:
        raise CoverageError(f"{path}: invalid CSV: {error}") from error
    if not rows:
        raise CoverageError(f"{path}: no data rows")
    return data, rows


def classify(row):
    if (
        row["bytes"] == RECOGNIZED_BYTES
        and row["mnemonic"] == RECOGNIZED_MNEMONIC
        and row["notes"] == RECOGNIZED_NOTES
    ):
        return "recognized-two-byte-opcode"
    if row["mnemonic"] == "int3":
        return "explicit-breakpoint-mnemonic"
    if re.fullmatch(r"opcode_0x[0-9a-f]{2}", row["mnemonic"]):
        return "unclassified-single-byte-opcode"
    return "other-observed-mnemonic"


def read_summary(path):
    if path is None:
        return None
    data = read_bounded(path, "static summary JSON")
    try:
        document = json.loads(data)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise CoverageError(f"{path}: not valid JSON: {error}") from error
    if not isinstance(document, dict):
        raise CoverageError(f"{path}: expected a JSON object")
    for name in ("recognized_unsupported_slots",):
        if name in document and (
            type(document[name]) is not int or document[name] < 0
        ):
            raise CoverageError(f"{path}.{name}: expected a nonnegative integer")
    if "first_unsupported_dbt_rva" in document:
        value = document["first_unsupported_dbt_rva"]
        if not isinstance(value, str) or not HEX_VALUE.fullmatch(value.lower()):
            raise CoverageError(f"{path}.first_unsupported_dbt_rva: expected a 0x-prefixed RVA")
    if "sha256" in document and (
        not isinstance(document["sha256"], str) or not SHA256.fullmatch(document["sha256"].lower())
    ):
        raise CoverageError(f"{path}.sha256: expected 64 hexadecimal digits")
    return document


def derive(path, rows, summary=None):
    unsupported = [
        row for row in rows if not row["dbt_supported"] or not row["interp_supported"]
    ]
    dbt_unsupported = [row for row in rows if not row["dbt_supported"]]
    interp_unsupported = [row for row in rows if not row["interp_supported"]]
    both_unsupported = [
        row for row in rows if not row["dbt_supported"] and not row["interp_supported"]
    ]
    recognized = [row for row in unsupported if classify(row) == "recognized-two-byte-opcode"]
    # The frozen report records traversal order, not ascending RVA order. Its
    # "first" blocker is the first unsupported DBT row encountered in the CSV.
    first_dbt = dbt_unsupported[0] if dbt_unsupported else None

    groups = {}
    for row in unsupported:
        name = row["mnemonic"]
        group = groups.setdefault(
            name,
            {
                "mnemonic": name,
                "classification": classify(row),
                "count": 0,
                "first_rva": row["rva"],
                "last_rva": row["rva"],
                "bytes": row["bytes"],
            },
        )
        group["count"] += 1
        group["last_rva"] = row["rva"]

    classifications = {name: 0 for name in CLASSIFICATIONS}
    for row in unsupported:
        classifications[classify(row)] += 1

    report = {
        "schema": 1,
        "coverage_sha256": hashlib.sha256(
            read_bounded(path, "CPU coverage CSV")
        ).hexdigest(),
        "rows": len(rows),
        "dbt_supported": sum(row["dbt_supported"] for row in rows),
        "interp_supported": sum(row["interp_supported"] for row in rows),
        "unsupported_rows": len(unsupported),
        "dbt_unsupported": len(dbt_unsupported),
        "interp_unsupported": len(interp_unsupported),
        "both_unsupported": len(both_unsupported),
        "recognized_unsupported_slots": len(recognized),
        "first_unsupported_dbt_rva": first_dbt["rva"] if first_dbt else None,
        "first_unsupported_row": (
            {
                "rva": first_dbt["rva"],
                "va": first_dbt["va"],
                "bytes": first_dbt["bytes"],
                "mnemonic": first_dbt["mnemonic"],
                "notes": first_dbt["notes"],
                "classification": classify(first_dbt),
            }
            if first_dbt
            else None
        ),
        "classifications": classifications,
        "unsupported_groups": [groups[name] for name in sorted(groups)],
        "summary_checked": summary is not None,
        "evidence": "static PE-byte observation only",
    }
    if summary is not None:
        report["candidate_sha256"] = summary.get("sha256")
        if "recognized_unsupported_slots" in summary:
            if summary["recognized_unsupported_slots"] != len(recognized):
                raise CoverageError(
                    f"static summary recognized_unsupported_slots is "
                    f"{summary['recognized_unsupported_slots']}, expected {len(recognized)}"
                )
        if "first_unsupported_dbt_rva" in summary:
            expected = summary["first_unsupported_dbt_rva"].lower()
            actual = report["first_unsupported_dbt_rva"].lower() if first_dbt else None
            if actual != expected:
                raise CoverageError(
                    f"static summary first_unsupported_dbt_rva is {expected}, expected {actual}"
                )
    return report


def render_markdown(report):
    lines = [
        "# Static CPU-coverage triage",
        "",
        f"Coverage CSV SHA-256: `{report['coverage_sha256']}`.",
        "",
        (
            f"{report['rows']} sampled slots: "
            f"{report['dbt_supported']} DBT-supported, "
            f"{report['interp_supported']} interpreter-supported and "
            f"{report['unsupported_rows']} unsupported by at least one engine. "
            f"First unsupported DBT RVA: "
            f"`{report['first_unsupported_dbt_rva'] or 'none'}`."
        ),
        "",
        "This is a static PE-byte observation at the revision that produced the "
        "CSV. It is not guest execution, decoder verification, hardware evidence "
        "or a game compatibility result.",
        "",
        "| Observed classification | Unsupported slots |",
        "| --- | ---: |",
    ]
    for name in CLASSIFICATIONS:
        lines.append(f"| {name} | {report['classifications'][name]} |")
    lines.extend(["", "| Observed mnemonic | Slots | First RVA | Last RVA | Classification |", "| --- | ---: | --- | --- | --- |"])
    for row in report["unsupported_groups"]:
        lines.append(
            f"| {row['mnemonic']} | {row['count']} | {row['first_rva']} | "
            f"{row['last_rva']} | {row['classification']} |"
        )
    first = report["first_unsupported_row"]
    lines.extend(["", "## First blocker", ""])
    if first is None:
        lines.append("No unsupported DBT row is present in this sample.")
    else:
        lines.append(
            f"`{first['rva']}` (`{first['va']}`): `{first['bytes']}` recorded as "
            f"`{first['mnemonic']}` with notes `{first['notes']}`. Classification: "
            f"`{first['classification']}`."
        )
    if report["summary_checked"]:
        lines.extend(
            [
                "",
                "The optional static summary count and first blocker RVA were checked "
                "against the CSV. Its candidate digest is an identity label only.",
            ]
        )
    return "\n".join(lines).rstrip() + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coverage", type=Path, required=True, help="frozen cpu_coverage.csv")
    parser.add_argument(
        "--summary",
        type=Path,
        help="optional candidate_static_report.json to check against the CSV",
    )
    parser.add_argument("--format", choices=("json", "markdown"), default="markdown")
    args = parser.parse_args(argv)
    try:
        _, rows = read_rows(args.coverage)
        summary = read_summary(args.summary)
        report = derive(args.coverage, rows, summary)
    except CoverageError as error:
        print(f"cpu coverage: {error}", file=sys.stderr)
        return 2
    if args.format == "json":
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        sys.stdout.write(render_markdown(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
