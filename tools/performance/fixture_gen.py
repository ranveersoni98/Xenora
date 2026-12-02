#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fast clean-room PE32+ and execution-trace benchmark fixture generator.

Generates deterministic, executable x86-64 PE32+ benchmark binaries (`alu-loop`,
`branch-loop`, `mem-stride`, `multi-section`) and large synthetic trace/coverage
datasets using precompiled struct packers and buffered chunk streaming.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import gc
import hashlib
import json
from pathlib import Path
import struct
import sys
import tempfile
import time
import tracemalloc
from typing import Any


IO_BUFFER_BYTES = 256 * 1024
_HEADER_SIZE = 0x200
_IMAGE_BASE = 0x1_4000_0000
_PACK_U32 = struct.Struct("<I")
_PACK_COFF = struct.Struct("<HHIIIHH")
_PACK_OPT_STD = struct.Struct("<HBBIIIII")
_PACK_OPT_WIN = struct.Struct("<QIIHHHHHHIIIIHHQQQQII")
_PACK_SECTION = struct.Struct("<8sIIIIIIHHI")
_LARGE_UNIT = b"\x48\x83\xc0\x01"
_ROW_SUFFIXES = tuple(
    f",48 89 c8,op_{k},{'true' if (k & 3) else 'false'},true,{'ok' if (k & 3) else 'executed by shared semantics'}\n"
    for k in range(64)
)


def _make_base_pe_header() -> bytes:
    buf = bytearray(_HEADER_SIZE)
    buf[0:2] = b"MZ"
    _PACK_U32.pack_into(buf, 0x3C, 0x80)
    buf[0x80:0x84] = b"PE\0\0"
    _PACK_COFF.pack_into(buf, 0x84, 0x8664, 1, 0, 0, 0, 240, 0x0022)
    opt = 0x98
    _PACK_OPT_STD.pack_into(buf, opt, 0x020B, 14, 0, 0, 0, 0, 0x1000, 0x1000)
    _PACK_OPT_WIN.pack_into(
        buf,
        opt + 24,
        _IMAGE_BASE,
        0x1000,
        0x200,
        6,
        0,
        0,
        0,
        6,
        0,
        0,
        0,
        _HEADER_SIZE,
        0,
        3,
        0x8160,
        0x100000,
        0x1000,
        0x100000,
        0x1000,
        0,
        16,
    )
    sec = opt + 240
    _PACK_SECTION.pack_into(
        buf,
        sec,
        b".text\x00\x00\x00",
        0,
        0x1000,
        0,
        _HEADER_SIZE,
        0,
        0,
        0,
        0,
        0x60000020,
    )
    return bytes(buf)


_BASE_PE_HEADER = _make_base_pe_header()


@dataclass(frozen=True)
class FixtureSpec:
    """Generated PE32+ fixture metadata and expected guest semantics."""

    kind: str
    iterations: int
    guest_instructions: int
    code_bytes: int
    file_bytes: int
    sha256: str


def _encode_machine_code(kind: str, iterations: int) -> tuple[bytes, int]:
    """Assemble clean-room x86-64 instruction stream for a benchmark kernel."""
    if iterations <= 0:
        raise ValueError("iterations must be positive")
    code = bytearray()
    if kind == "alu-loop":
        # mov rcx, iterations; xor eax, eax; loop: add rax, rcx; dec rcx; jnz loop; hlt
        code += b"\x48\xb9" + struct.pack("<Q", iterations)
        code += b"\x31\xc0"
        loop_start = len(code)
        code += b"\x48\x01\xc8"
        code += b"\x48\xff\xc9"
        rel = loop_start - (len(code) + 2)
        code += b"\x75" + struct.pack("<b", rel)
        code += b"\xf4"
        return bytes(code), iterations * 3 + 3

    if kind == "mem-stride":
        # mov rcx, iterations; sub rsp, 64; loop: add rax, rcx; mov [rsp], rax; dec rcx; jnz loop; add rsp, 64; hlt
        code += b"\x48\xb9" + struct.pack("<Q", iterations)
        code += b"\x48\x83\xec\x40"
        loop_start = len(code)
        code += b"\x48\x01\xc8"
        code += b"\x48\x89\x04\x24"
        code += b"\x48\xff\xc9"
        rel = loop_start - (len(code) + 2)
        code += b"\x75" + struct.pack("<b", rel)
        code += b"\x48\x83\xc4\x40\xf4"
        return bytes(code), iterations * 4 + 4

    if kind == "branch-loop":
        # Alternates taken/not-taken parity branch inside loop
        # mov rcx, iterations; xor eax, eax; loop: test cl, 1; jz +3; add rax, 1; dec rcx; jnz loop; hlt
        code += b"\x48\xb9" + struct.pack("<Q", iterations)
        code += b"\x31\xc0"
        loop_start = len(code)
        code += b"\xf6\xc1\x01"      # test cl, 1 (3B)
        code += b"\x74\x04"          # jz +4 (skip 4-byte add rax, 1)
        code += b"\x48\x83\xc0\x01"  # add rax, 1 (4B)
        code += b"\x48\xff\xc9"      # dec rcx (3B)
        rel = loop_start - (len(code) + 2)
        code += b"\x75" + struct.pack("<b", rel)
        code += b"\xf4"
        # Exact guest instruction count depends on odd/even iterations (4 or 5 per iter + 3)
        odd = (iterations + 1) // 2
        even = iterations // 2
        return bytes(code), odd * 5 + even * 4 + 3

    if kind == "large-text":
        # Generates `iterations` repeated 4-byte `add rax, 1` instructions ending in `hlt`.
        unit = b"\x48\x83\xc0\x01"
        buf = bytearray(iterations * 4 + 1)
        mv = memoryview(buf)
        mv[: iterations * 4] = unit * iterations
        buf[-1] = 0xF4
        return bytes(buf), iterations + 1

    raise ValueError(f"unknown fixture kind {kind!r}")


def build_pe32plus_bytes(kind: str, iterations: int) -> tuple[bytes, int, int]:
    """Build a valid PE32+ executable cleanly into one pre-sized bytearray."""
    if kind == "large-text":
        if iterations <= 0:
            raise ValueError("iterations must be positive")
        virt_size = iterations * 4 + 1
        guest_insns = iterations + 1
        raw_size = (virt_size + 511) & ~511
        size_of_image = 0x1000 + ((virt_size + 0xFFF) & ~0xFFF)
        buf = bytearray(_HEADER_SIZE + raw_size)
        buf[:_HEADER_SIZE] = _BASE_PE_HEADER
        _PACK_U32.pack_into(buf, 0x9C, raw_size)
        _PACK_U32.pack_into(buf, 0xD0, size_of_image)
        _PACK_U32.pack_into(buf, 0x190, virt_size)
        _PACK_U32.pack_into(buf, 0x198, raw_size)
        end_code = _HEADER_SIZE + iterations * 4
        buf[_HEADER_SIZE:end_code] = _LARGE_UNIT * iterations
        buf[end_code] = 0xF4
        return bytes(buf), virt_size, guest_insns

    code, guest_insns = _encode_machine_code(kind, iterations)
    virt_size = len(code)
    raw_size = (virt_size + 511) & ~511
    size_of_image = 0x1000 + ((virt_size + 0xFFF) & ~0xFFF)
    buf = bytearray(_HEADER_SIZE + raw_size)
    buf[:_HEADER_SIZE] = _BASE_PE_HEADER
    _PACK_U32.pack_into(buf, 0x9C, raw_size)
    _PACK_U32.pack_into(buf, 0xD0, size_of_image)
    _PACK_U32.pack_into(buf, 0x190, virt_size)
    _PACK_U32.pack_into(buf, 0x198, raw_size)
    buf[_HEADER_SIZE : _HEADER_SIZE + virt_size] = code
    return bytes(buf), virt_size, guest_insns


def build_pe32plus(kind: str, iterations: int) -> tuple[bytes, FixtureSpec]:
    """Build a valid PE32+ executable cleanly and return bytes + metadata."""
    data, code_bytes, guest_insns = build_pe32plus_bytes(kind, iterations)
    spec = FixtureSpec(
        kind=kind,
        iterations=iterations,
        guest_instructions=guest_insns,
        code_bytes=code_bytes,
        file_bytes=len(data),
        sha256=hashlib.sha256(data).hexdigest(),
    )
    return data, spec


def _naive_build_pe_concat(kind: str, iterations: int) -> bytes:
    """Naive baseline using repeated Vec/bytes concatenation and per-chunk packing."""
    code, _ = _encode_machine_code(kind, iterations)
    raw_size = (len(code) + 511) & ~511
    virt_size = len(code)
    size_of_image = 0x1000 + ((virt_size + 0xFFF) & ~0xFFF)
    pe = b"MZ" + b"\x00" * (0x3C - 2) + struct.pack("<I", 0x80)
    pe += b"\x00" * (0x80 - len(pe)) + b"PE\0\0"
    pe += struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 240, 0x0022)
    pe += struct.pack("<HBBIIIII", 0x020B, 14, 0, raw_size, 0, 0, 0x1000, 0x1000)
    pe += struct.pack(
        "<QIIHHHHHHIIIIHHQQQQII",
        _IMAGE_BASE,
        0x1000,
        0x200,
        6,
        0,
        0,
        0,
        6,
        0,
        0,
        size_of_image,
        _HEADER_SIZE,
        0,
        3,
        0x8160,
        0x100000,
        0x1000,
        0x100000,
        0x1000,
        0,
        16,
    )
    pe += b"\x00" * (16 * 8)
    pe += struct.pack(
        "<8sIIIIIIHHI",
        b".text\x00\x00\x00",
        virt_size,
        0x1000,
        raw_size,
        _HEADER_SIZE,
        0,
        0,
        0,
        0,
        0x60000020,
    )
    pe += b"\x00" * (_HEADER_SIZE - len(pe))
    pe += code + b"\x00" * (raw_size - len(code))
    return pe


def stream_coverage_fixture(path: Path, rows: int, *, compute_sha256: bool = True) -> dict[str, Any]:
    """Stream a large deterministic `cpu_coverage.csv` corpus directly to disk."""
    path.parent.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256() if compute_sha256 else None
    header = b"rva,va,bytes,mnemonic,dbt_supported,interp_supported,notes\n"
    chunk_rows = 1024
    written = 0
    suffixes = _ROW_SUFFIXES
    with path.open("wb", buffering=IO_BUFFER_BYTES) as fp:
        fp.write(header)
        if digest is not None:
            digest.update(header)
        written += len(header)
        buf: list[str] = []
        append = buf.append
        for i in range(rows):
            append(f"0x{0x1000 + i * 4:08x},0x{0x140001000 + i * 4:016x}{suffixes[i & 63]}")
            if len(buf) >= chunk_rows:
                raw = "".join(buf).encode("ascii")
                fp.write(raw)
                if digest is not None:
                    digest.update(raw)
                written += len(raw)
                buf.clear()
        if buf:
            raw = "".join(buf).encode("ascii")
            fp.write(raw)
            if digest is not None:
                digest.update(raw)
            written += len(raw)
    out = {"path": str(path), "rows": rows, "bytes": written}
    if digest is not None:
        out["sha256"] = digest.hexdigest()
    return out


def _naive_coverage_fixture(path: Path, rows: int) -> None:
    lines = ["rva,va,bytes,mnemonic,dbt_supported,interp_supported,notes\n"]
    for i in range(rows):
        dbt = "true" if (i & 3) else "false"
        note = "ok" if (i & 3) else "executed by shared semantics"
        lines.append(
            f"0x{0x1000 + i * 4:08x},0x{0x140001000 + i * 4:016x},48 89 c8,op_{i & 63},{dbt},true,{note}\n"
        )
    path.write_text("".join(lines), encoding="utf-8")


def _trace_heap(fn, *args, **kwargs) -> int:
    gc.collect()
    tracemalloc.start()
    fn(*args, **kwargs)
    _, peak = tracemalloc.get_traced_memory()
    tracemalloc.stop()
    return peak


def run_generator_benchmark(pe_reps: int = 1000, trace_rows: int = 200_000) -> dict[str, Any]:
    """Compare naive concatenation/materialization vs pre-sized/streaming fixture generation."""
    gc.collect()
    t0 = time.perf_counter()
    naive_pe = b""
    for _ in range(pe_reps):
        naive_pe = _naive_build_pe_concat("large-text", 4096)
    naive_pe_ms = (time.perf_counter() - t0) * 1e3

    gc.collect()
    t0 = time.perf_counter()
    fast_pe = b""
    for _ in range(pe_reps):
        fast_pe, _, _ = build_pe32plus_bytes("large-text", 4096)
    fast_pe_ms = (time.perf_counter() - t0) * 1e3

    if naive_pe != fast_pe:
        raise AssertionError("pre-sized PE builder output differs from naive builder")

    with tempfile.TemporaryDirectory(prefix="xenora-fixture-bench-") as tmp:
        root = Path(tmp)
        naive_path = root / "naive.csv"
        stream_path = root / "stream.csv"

        gc.collect()
        t0 = time.perf_counter()
        _naive_coverage_fixture(naive_path, trace_rows)
        naive_csv_ms = (time.perf_counter() - t0) * 1e3

        gc.collect()
        t0 = time.perf_counter()
        meta = stream_coverage_fixture(stream_path, trace_rows, compute_sha256=False)
        stream_csv_ms = (time.perf_counter() - t0) * 1e3

        naive_csv_heap = _trace_heap(_naive_coverage_fixture, naive_path, trace_rows)
        stream_csv_heap = _trace_heap(stream_coverage_fixture, stream_path, trace_rows, compute_sha256=False)

        with naive_path.open("rb") as nf, stream_path.open("rb") as sf:
            if hashlib.file_digest(nf, "sha256").hexdigest() != hashlib.file_digest(sf, "sha256").hexdigest():
                raise AssertionError("streamed CSV fixture differs from naive fixture")

        return {
            "schema_version": 1,
            "pe_generation": {
                "iterations": pe_reps,
                "pe_bytes": len(fast_pe),
                "naive_ms": round(naive_pe_ms, 2),
                "optimized_ms": round(fast_pe_ms, 2),
                "speedup": round(naive_pe_ms / max(fast_pe_ms, 1e-6), 2),
            },
            "trace_corpus_generation": {
                "rows": trace_rows,
                "bytes": meta["bytes"],
                "naive_ms": round(naive_csv_ms, 2),
                "streaming_ms": round(stream_csv_ms, 2),
                "speedup": round(naive_csv_ms / max(stream_csv_ms, 1e-6), 2),
                "naive_peak_heap_bytes": naive_csv_heap,
                "streaming_peak_heap_bytes": stream_csv_heap,
                "memory_reduction_ratio": round(naive_csv_heap / max(stream_csv_heap, 1), 2),
            },
        }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_pe = sub.add_parser("pe", help="generate an executable clean-room PE32+ fixture")
    p_pe.add_argument("kind", choices=["alu-loop", "mem-stride", "branch-loop", "large-text"])
    p_pe.add_argument("--iterations", type=int, default=1_000_000)
    p_pe.add_argument("--out", type=Path, required=True)

    p_cov = sub.add_parser("coverage-csv", help="stream a synthetic cpu_coverage.csv fixture")
    p_cov.add_argument("--rows", type=int, default=100_000)
    p_cov.add_argument("--out", type=Path, required=True)

    p_bench = sub.add_parser("benchmark", help="benchmark naive vs optimized fixture generation")
    p_bench.add_argument("--pe-reps", type=int, default=1000)
    p_bench.add_argument("--trace-rows", type=int, default=200_000)

    args = parser.parse_args(argv)
    try:
        if args.command == "pe":
            data, spec = build_pe32plus(args.kind, args.iterations)
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_bytes(data)
            print(json.dumps(spec.__dict__, indent=2))
            return 0
        if args.command == "coverage-csv":
            print(json.dumps(stream_coverage_fixture(args.out, args.rows), indent=2))
            return 0
        if args.command == "benchmark":
            print(json.dumps(run_generator_benchmark(args.pe_reps, args.trace_rows), indent=2))
            return 0
        return 2
    except (OSError, ValueError) as error:
        print(f"fixture_gen: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
