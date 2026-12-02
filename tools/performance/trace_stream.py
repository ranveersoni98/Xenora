#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Streaming offline execution-trace and diagnostic report analyzer.

Processes arbitrarily large Xenora logs (`xenora run --trace`, `XENORA_JIT_TRACE`,
`xenora-acceptance` JSONL, and `xenora probe` CSV diagnostics) in a single
buffered I/O pass with O(unique groups) memory instead of materializing full
files or row lists in memory.
"""

from __future__ import annotations

import argparse
import csv
import gc
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
import tracemalloc
from typing import Any


IO_BUFFER_BYTES = 64 * 1024

_STAGE_RE = re.compile(r"^trace stage=(\S+)")
_EXIT_RE = re.compile(r"^trace stage=exit entry_steps=(\d+) exit=(.+)$")
_JIT_RECYCLED_RE = re.compile(r"^\[jit-cache\] recycled=(\d+) previous_used_bytes=(\d+)")
_STAGE_RE_B = re.compile(rb"^trace stage=(\S+)")
_EXIT_RE_B = re.compile(rb"^trace stage=exit entry_steps=(\d+) exit=(.+)$")
_JIT_RECYCLED_RE_B = re.compile(rb"^\[jit-cache\] recycled=(\d+) previous_used_bytes=(\d+)")
_COVERAGE_COLUMNS = ("rva", "va", "bytes", "mnemonic", "dbt_supported", "interp_supported", "notes")
_IMPORT_COLUMNS = ("module", "symbol_or_ordinal", "iat_rva", "import_kind")


def _iter_binary_line_batches(path: Path, hasher: Any, stats: list[int], chunk_bytes: int = IO_BUFFER_BYTES):
    """Stream raw line batches in C-sized binary chunks while updating a single-pass digest."""
    tail = b""
    with path.open("rb", buffering=0) as fp:
        while True:
            chunk = fp.read(chunk_bytes)
            if not chunk:
                break
            hasher.update(chunk)
            stats[0] += len(chunk)
            if tail:
                chunk = tail + chunk
            last_nl = chunk.rfind(b"\n")
            if last_nl == -1:
                tail = chunk
                continue
            head = chunk[:last_nl]
            tail = chunk[last_nl + 1 :]
            yield head.split(b"\n")
    if tail:
        yield [tail]


def _iter_utf8_lines(path: Path, hasher: Any, stats: list[int], chunk_bytes: int = IO_BUFFER_BYTES):
    """Stream UTF-8 lines in bounded binary chunks while hashing bytes once."""
    tail = b""
    with path.open("rb", buffering=0) as fp:
        while True:
            chunk = fp.read(chunk_bytes)
            if not chunk:
                break
            hasher.update(chunk)
            stats[0] += len(chunk)
            if tail:
                chunk = tail + chunk
            last_nl = chunk.rfind(b"\n")
            if last_nl == -1:
                tail = chunk
                continue
            text = chunk[: last_nl + 1].decode("utf-8", errors="strict")
            tail = chunk[last_nl + 1 :]
            yield from text.splitlines(keepends=True)
    if tail:
        yield tail.decode("utf-8", errors="strict")


def _parse_bool(value: str, where: str) -> bool:
    if value == "true":
        return True
    if value == "false":
        return False
    raise ValueError(f"{where}: expected 'true' or 'false', got {value!r}")


def _invalid_bool(path: Path, row_num: int, field: str, value: str) -> None:
    raise ValueError(f"{path}:{row_num}.{field}: expected 'true' or 'false', got {value!r}")


def stream_execution_trace(path: Path) -> dict[str, Any]:
    """Stream `xenora run --trace` and `XENORA_JIT_TRACE` logs in O(unique stages) memory."""
    stages: dict[bytes, int] = {}
    exit_reasons: dict[bytes, int] = {}
    total_lines = 0
    trace_lines = 0
    jit_recycles = 0
    total_entry_steps = 0
    programs: set[bytes] = set()
    hasher = hashlib.sha256()
    stats = [0]

    for batch in _iter_binary_line_batches(path, hasher, stats):
        for raw in batch:
            total_lines += 1
            s = raw[:-1] if raw.endswith(b"\r") else raw
            if s.startswith(b"trace "):
                trace_lines += 1
                if s.startswith(b"trace program="):
                    if len(programs) < 1024:
                        prog = s.split(b" ", 2)[1][8:]
                        programs.add(prog)
                elif s.startswith(b"trace stage=exit entry_steps=") and b" exit=" in s:
                    prefix, _, reason = s.partition(b" exit=")
                    steps_b = prefix[29:]
                    if steps_b.isdigit() and reason:
                        stages[b"exit"] = stages.get(b"exit", 0) + 1
                        total_entry_steps += int(steps_b)
                        exit_reasons[reason] = exit_reasons.get(reason, 0) + 1
                    elif m := _EXIT_RE_B.match(s):
                        stages[b"exit"] = stages.get(b"exit", 0) + 1
                        total_entry_steps += int(m.group(1))
                        r2 = m.group(2)
                        exit_reasons[r2] = exit_reasons.get(r2, 0) + 1
                elif s.startswith(b"trace stage="):
                    rest = s[12:]
                    sp = rest.find(b" ")
                    st = rest if sp == -1 else rest[:sp]
                    if st:
                        stages[st] = stages.get(st, 0) + 1
            elif s.startswith(b"[jit-cache] recycled="):
                if m := _JIT_RECYCLED_RE_B.match(s):
                    jit_recycles = max(jit_recycles, int(m.group(1)))

    return {
        "schema_version": 1,
        "kind": "execution_trace_summary",
        "sha256": hasher.hexdigest(),
        "bytes_processed": stats[0],
        "total_lines": total_lines,
        "trace_lines": trace_lines,
        "programs_sampled": sorted(p.decode("utf-8", errors="replace") for p in programs),
        "stage_counts": dict(sorted((k.decode("utf-8", errors="replace"), v) for k, v in stages.items())),
        "total_entry_steps": total_entry_steps,
        "exit_reasons": dict(sorted((k.decode("utf-8", errors="replace"), v) for k, v in exit_reasons.items())),
        "max_jit_recycles": jit_recycles,
    }


def stream_cpu_coverage_csv(path: Path) -> dict[str, Any]:
    """Stream `cpu_coverage.csv` in a single pass without retaining row dictionaries."""
    rows_count = 0
    dbt_supported = 0
    interp_supported = 0
    unsupported_rows = 0
    groups: dict[str, list[Any]] = {}
    first_unsupported: dict[str, str] | None = None
    hasher = hashlib.sha256()
    stats = [0]

    reader = csv.reader(_iter_utf8_lines(path, hasher, stats), strict=True)
    header = next(reader, None)
    if not header:
        raise ValueError(f"{path}: empty CSV file")
    col_index = {name: idx for idx, name in enumerate(header)}
    missing = set(_COVERAGE_COLUMNS) - col_index.keys()
    if missing:
        raise ValueError(f"{path}: missing columns {sorted(missing)}")

    idx_rva = col_index["rva"]
    idx_va = col_index["va"]
    idx_bytes = col_index["bytes"]
    idx_mnem = col_index["mnemonic"]
    idx_dbt = col_index["dbt_supported"]
    idx_interp = col_index["interp_supported"]
    idx_notes = col_index["notes"]
    expected_len = len(header)

    for row_num, row in enumerate(reader, 2):
        if len(row) != expected_len:
            raise ValueError(f"{path}:{row_num}: row column count mismatch")
        rows_count += 1
        dbt_s = row[idx_dbt]
        if dbt_s == "true":
            dbt = True
        elif dbt_s == "false":
            dbt = False
        else:
            _invalid_bool(path, row_num, "dbt_supported", dbt_s)
            dbt = False

        interp_s = row[idx_interp]
        if interp_s == "true":
            interp = True
        elif interp_s == "false":
            interp = False
        else:
            _invalid_bool(path, row_num, "interp_supported", interp_s)
            interp = False

        dbt_supported += dbt
        interp_supported += interp
        if not dbt or not interp:
            unsupported_rows += 1
            mnem = row[idx_mnem]
            rva = row[idx_rva]
            grp = groups.get(mnem)
            if grp is None:
                groups[mnem] = [1, rva, rva]
            else:
                grp[0] += 1
                grp[2] = rva
            if not dbt and first_unsupported is None:
                first_unsupported = {
                    "rva": rva,
                    "va": row[idx_va],
                    "bytes": row[idx_bytes],
                    "mnemonic": mnem,
                    "notes": row[idx_notes],
                }

    if rows_count == 0:
        raise ValueError(f"{path}: no data rows")

    group_rows = [
        {"mnemonic": mnem, "count": data[0], "first_rva": data[1], "last_rva": data[2]}
        for mnem, data in sorted(groups.items(), key=lambda kv: (-kv[1][0], kv[0]))
    ]
    return {
        "schema_version": 1,
        "kind": "cpu_coverage_stream_summary",
        "sha256": hasher.hexdigest(),
        "bytes_processed": stats[0],
        "rows": rows_count,
        "dbt_supported": dbt_supported,
        "interp_supported": interp_supported,
        "unsupported_rows": unsupported_rows,
        "first_unsupported_dbt": first_unsupported,
        "unsupported_groups": group_rows,
    }


def stream_jsonl_acceptance(path: Path) -> dict[str, Any]:
    """Stream acceptance/benchmark JSONL records line-by-line with bounded memory."""
    records = 0
    statuses: dict[str, int] = {}
    groups: dict[str, int] = {}
    failed_metrics: list[str] = []
    hasher = hashlib.sha256()
    stats = [0]

    line_num = 0
    for batch in _iter_binary_line_batches(path, hasher, stats):
        for raw_line in batch:
            line_num += 1
            stripped = raw_line.strip()
            if not stripped:
                continue
            row = json.loads(stripped)
            if not isinstance(row, dict):
                raise ValueError(f"{path}:{line_num}: expected JSON object")
            records += 1
            st = str(row.get("status", "unknown"))
            statuses[st] = statuses.get(st, 0) + 1
            metric = str(row.get("metric", row.get("fixture", "unknown")))
            grp = metric.split("/", 1)[0]
            groups[grp] = groups.get(grp, 0) + 1
            if st in {"fail", "failed"} and len(failed_metrics) < 100:
                failed_metrics.append(metric)

    return {
        "schema_version": 1,
        "kind": "jsonl_stream_summary",
        "sha256": hasher.hexdigest(),
        "bytes_processed": stats[0],
        "records": records,
        "status_counts": dict(sorted(statuses.items())),
        "group_counts": dict(sorted(groups.items())),
        "failed_sample": failed_metrics,
    }


def _naive_cpu_coverage_baseline(path: Path) -> dict[str, Any]:
    """Reference baseline mimicking full-file read + DictReader row list materialization."""
    data = path.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    text = data.decode("utf-8")
    reader = csv.DictReader(io.StringIO(text, newline=""), strict=True)
    rows = list(reader)
    if not rows:
        raise ValueError(f"{path}: no data rows")
    dbt_supported = 0
    interp_supported = 0
    unsupported_rows = 0
    groups: dict[str, list[Any]] = {}
    first_unsupported: dict[str, str] | None = None
    for idx, row in enumerate(rows, 2):
        dbt = _parse_bool(row["dbt_supported"], f"{path}:{idx}.dbt_supported")
        interp = _parse_bool(row["interp_supported"], f"{path}:{idx}.interp_supported")
        dbt_supported += dbt
        interp_supported += interp
        if not dbt or not interp:
            unsupported_rows += 1
            mnem = row["mnemonic"]
            rva = row["rva"]
            grp = groups.get(mnem)
            if grp is None:
                groups[mnem] = [1, rva, rva]
            else:
                grp[0] += 1
                grp[2] = rva
            if not dbt and first_unsupported is None:
                first_unsupported = {
                    "rva": rva,
                    "va": row["va"],
                    "bytes": row["bytes"],
                    "mnemonic": mnem,
                    "notes": row["notes"],
                }
    group_rows = [
        {"mnemonic": mnem, "count": data[0], "first_rva": data[1], "last_rva": data[2]}
        for mnem, data in sorted(groups.items(), key=lambda kv: (-kv[1][0], kv[0]))
    ]
    return {
        "schema_version": 1,
        "kind": "cpu_coverage_stream_summary",
        "sha256": digest,
        "bytes_processed": len(data),
        "rows": len(rows),
        "dbt_supported": dbt_supported,
        "interp_supported": interp_supported,
        "unsupported_rows": unsupported_rows,
        "first_unsupported_dbt": first_unsupported,
        "unsupported_groups": group_rows,
    }


def _naive_trace_baseline(path: Path) -> dict[str, Any]:
    """Reference baseline loading entire trace log via read_text() + splitlines()."""
    raw_bytes = path.read_bytes()
    digest = hashlib.sha256(raw_bytes).hexdigest()
    lines = raw_bytes.decode("utf-8", errors="replace").splitlines()
    stages: dict[str, int] = {}
    exit_reasons: dict[str, int] = {}
    trace_lines = 0
    jit_recycles = 0
    total_entry_steps = 0
    programs: set[str] = set()
    for s in lines:
        if s.startswith("trace "):
            trace_lines += 1
            if s.startswith("trace program="):
                prog = s.split(" ", 2)[1].removeprefix("program=")
                if len(programs) < 1024:
                    programs.add(prog)
            elif m := _EXIT_RE.match(s):
                stages["exit"] = stages.get("exit", 0) + 1
                total_entry_steps += int(m.group(1))
                reason = m.group(2)
                exit_reasons[reason] = exit_reasons.get(reason, 0) + 1
            elif m := _STAGE_RE.match(s):
                st = m.group(1)
                stages[st] = stages.get(st, 0) + 1
        elif m := _JIT_RECYCLED_RE.match(s):
            jit_recycles = max(jit_recycles, int(m.group(1)))
    return {
        "schema_version": 1,
        "kind": "execution_trace_summary",
        "sha256": digest,
        "bytes_processed": len(raw_bytes),
        "total_lines": len(lines),
        "trace_lines": trace_lines,
        "programs_sampled": sorted(programs),
        "stage_counts": dict(sorted(stages.items())),
        "total_entry_steps": total_entry_steps,
        "exit_reasons": dict(sorted(exit_reasons.items())),
        "max_jit_recycles": jit_recycles,
    }


def _measure_fn(fn, arg: Path) -> tuple[dict[str, Any], float, int]:
    """Measure wall time without tracemalloc distortion, then trace peak Python heap."""
    gc.collect()
    t0 = time.perf_counter()
    res = fn(arg)
    elapsed_ms = (time.perf_counter() - t0) * 1e3
    gc.collect()
    tracemalloc.start()
    fn(arg)
    _, peak_bytes = tracemalloc.get_traced_memory()
    tracemalloc.stop()
    return res, elapsed_ms, peak_bytes


def run_streaming_benchmark(rows: int = 250_000) -> dict[str, Any]:
    """Benchmark naive full-load vs streaming analysis on large synthetic CSV and trace logs."""
    with tempfile.TemporaryDirectory(prefix="xenora-stream-bench-") as tmp:
        root = Path(tmp)
        csv_path = root / "cpu_coverage_large.csv"
        with csv_path.open("w", encoding="utf-8", buffering=IO_BUFFER_BYTES, newline="") as fp:
            fp.write("rva,va,bytes,mnemonic,dbt_supported,interp_supported,notes\n")
            block = []
            for i in range(rows):
                dbt = "true" if (i & 3) else "false"
                note = "ok" if (i & 3) else "executed by shared semantics"
                block.append(
                    f"0x{0x1000 + i * 4:08x},0x{0x140001000 + i * 4:016x},48 89 c8,op_{i & 63},{dbt},true,{note}\n"
                )
                if len(block) >= 4096:
                    fp.write("".join(block))
                    block.clear()
            if block:
                fp.write("".join(block))

        trace_path = root / "execution_trace_large.log"
        with trace_path.open("w", encoding="utf-8", buffering=IO_BUFFER_BYTES) as fp:
            block = []
            for i in range(rows):
                mod = i % 6
                if mod == 0:
                    block.append(f"trace program=guest_{i % 8}.exe policy=any entry_step_limit=none wall_limit_ms=15000\n")
                elif mod == 1:
                    block.append("trace stage=parsed sections=3 entry_rva=0x1000\n")
                elif mod == 2:
                    block.append("trace stage=mapped base=0x150000000 entry_va=0x150001000\n")
                elif mod == 3:
                    block.append("[jit-cache] recycled=1 previous_used_bytes=2097152 capacity_bytes=4194304\n")
                elif mod == 4:
                    block.append("trace stage=entering rip=0x150001000\n")
                else:
                    block.append("trace stage=exit entry_steps=10000 exit=ProcessExit(0)\n")
                if len(block) >= 4096:
                    fp.write("".join(block))
                    block.clear()
            if block:
                fp.write("".join(block))

        base_csv, base_csv_ms, base_csv_heap = _measure_fn(_naive_cpu_coverage_baseline, csv_path)
        opt_csv, opt_csv_ms, opt_csv_heap = _measure_fn(stream_cpu_coverage_csv, csv_path)
        if base_csv != opt_csv:
            raise AssertionError("streaming CSV output differs from naive baseline")

        base_tr, base_tr_ms, base_tr_heap = _measure_fn(_naive_trace_baseline, trace_path)
        opt_tr, opt_tr_ms, opt_tr_heap = _measure_fn(stream_execution_trace, trace_path)
        if base_tr != opt_tr:
            raise AssertionError("streaming trace output differs from naive baseline")

        return {
            "schema_version": 1,
            "rows": rows,
            "csv_coverage": {
                "file_bytes": csv_path.stat().st_size,
                "baseline_ms": round(base_csv_ms, 2),
                "streaming_ms": round(opt_csv_ms, 2),
                "speedup": round(base_csv_ms / max(opt_csv_ms, 1e-6), 2),
                "baseline_peak_heap_bytes": base_csv_heap,
                "streaming_peak_heap_bytes": opt_csv_heap,
                "memory_reduction_ratio": round(base_csv_heap / max(opt_csv_heap, 1), 2),
            },
            "execution_trace": {
                "file_bytes": trace_path.stat().st_size,
                "baseline_ms": round(base_tr_ms, 2),
                "streaming_ms": round(opt_tr_ms, 2),
                "speedup": round(base_tr_ms / max(opt_tr_ms, 1e-6), 2),
                "baseline_peak_heap_bytes": base_tr_heap,
                "streaming_peak_heap_bytes": opt_tr_heap,
                "memory_reduction_ratio": round(base_tr_heap / max(opt_tr_heap, 1), 2),
            },
        }


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    for name, help_text in (
        ("trace", "stream execution trace log"),
        ("coverage", "stream probe cpu_coverage.csv"),
        ("jsonl", "stream acceptance JSONL output"),
    ):
        p = sub.add_parser(name, help=help_text)
        p.add_argument("path", type=Path)

    p_bench = sub.add_parser("benchmark", help="benchmark naive full-load vs streaming memory & speed")
    p_bench.add_argument("--rows", type=int, default=250_000)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "trace":
            result = stream_execution_trace(args.path)
        elif args.command == "coverage":
            result = stream_cpu_coverage_csv(args.path)
        elif args.command == "jsonl":
            result = stream_jsonl_acceptance(args.path)
        elif args.command == "benchmark":
            result = run_streaming_benchmark(args.rows)
        else:
            parser.error(f"unknown command {args.command}")
            return 2
        print(json.dumps(result, indent=2, sort_keys=True))
        return 0
    except (OSError, ValueError, csv.Error, json.JSONDecodeError) as error:
        print(f"trace_stream: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
