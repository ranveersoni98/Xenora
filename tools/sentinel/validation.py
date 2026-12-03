#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation SENTINEL Phase 5: clean-room authored guest fixtures & diagnostic validation."""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
from typing import Any

_HEADER_SIZE = 0x200
_IMAGE_BASE = 0x1_4000_0000
_PACK_U32 = struct.Struct("<I")
_PACK_U64 = struct.Struct("<Q")
_PACK_COFF = struct.Struct("<HHIIIHH")
_PACK_OPT_STD = struct.Struct("<HBBIIIII")
_PACK_OPT_WIN = struct.Struct("<QIIHHHHHHIIIIHHQQQQII")
_PACK_SECTION = struct.Struct("<8sIIIIIIHHI")
_PACK_IMPORT_DESC = struct.Struct("<IIIII")

_EXIT_RE = re.compile(r"^trace stage=exit entry_steps=(\d+) exit=(.+)$", re.M)
_STOPPED_RE = re.compile(r"the program stopped without exiting after (\d+) entry steps:\s*(.+)$", re.M)


@dataclass(frozen=True)
class AuthoredFixtureExpectation:
    """Deterministic expected Xenora execution outcome for a clean-room authored PE."""

    name: str
    path: str
    expected_steps: int | None
    expected_exit_substring: str
    expected_failure_substring: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def build_pe_fixture(kind: str, *, iterations: int = 10_000) -> tuple[bytes, int | None, str]:
    """Assemble an independent clean-room x86-64 PE32+ binary for diagnostic validation.

    Supported kinds:
    - `halt-loop`: bounded ALU countdown loop terminating cleanly on `Halt` (`3*iterations + 3` steps).
    - `divide-error`: integer division by zero triggering `DivideError` at step 4.
    - `illegal-ud2`: architecturally invalid `ud2` (`0f 0b`) triggering `IllegalInstruction`.
    - `null-read`: dereferences unmapped zero pointer (`[rax]` where `rax=0`) triggering `MemoryFault`.
    - `unresolved-import`: valid `.idata` import descriptor referencing `sentinel_missing.dll!SentinelMissingProc`.
    """
    if kind == "halt-loop":
        if iterations <= 0:
            raise ValueError("iterations must be positive")
        code = bytearray()
        code += b"\x48\xb9" + _PACK_U64.pack(iterations)  # mov rcx, imm64
        code += b"\x31\xc0"  # xor eax, eax
        loop_start = len(code)
        code += b"\x48\x01\xc8"  # add rax, rcx
        code += b"\x48\xff\xc9"  # dec rcx
        rel = loop_start - (len(code) + 2)
        code += b"\x75" + struct.pack("<b", rel)  # jnz loop_start
        code += b"\xf4"  # hlt
        return _pack_pe32plus(bytes(code), idata=None), iterations * 3 + 3, "Halt"

    if kind == "divide-error":
        # xor ecx, ecx; xor edx, edx; mov eax, 10; div ecx; hlt
        code = b"\x31\xc9\x31\xd2\xb8\x0a\x00\x00\x00\xf7\xf1\xf4"
        return _pack_pe32plus(code, idata=None), 3, "DivideError"

    if kind == "illegal-ud2":
        # nop; ud2; hlt
        code = b"\x90\x0f\x0b\xf4"
        return _pack_pe32plus(code, idata=None), 1, "IllegalInstruction"

    if kind == "null-read":
        # xor eax, eax; mov eax, [rax]; hlt
        code = b"\x31\xc0\x8b\x00\xf4"
        return _pack_pe32plus(code, idata=None), 1, "MemoryFault"

    if kind == "unresolved-import":
        idata = bytearray(0x200)
        # Import descriptor 0 at RVA 0x2000: INT=0x2030, Name=0x2060, IAT=0x2040
        _PACK_IMPORT_DESC.pack_into(idata, 0x00, 0x2030, 0, 0, 0x2060, 0x2040)
        # INT / IAT entries pointing to IMAGE_IMPORT_BY_NAME at RVA 0x2080
        _PACK_U64.pack_into(idata, 0x30, 0x2080)
        _PACK_U64.pack_into(idata, 0x40, 0x2080)
        dll_name = b"sentinel_missing.dll\x00"
        idata[0x60 : 0x60 + len(dll_name)] = dll_name
        # Hint=0 (2 bytes) + function name
        sym_entry = b"\x00\x00SentinelMissingProc\x00"
        idata[0x80 : 0x80 + len(sym_entry)] = sym_entry
        # call qword ptr [rip + 0x103a] (targets 0x1006 + 0x103a = 0x2040); hlt
        code = b"\xff\x15\x3a\x10\x00\x00\xf4"
        return (
            _pack_pe32plus(code, idata=bytes(idata), import_dir=(0x2000, 40)),
            None,
            "sentinel_missing.dll!SentinelMissingProc",
        )

    raise ValueError(f"unknown authored fixture kind: {kind!r}")


def _pack_pe32plus(
    code: bytes,
    *,
    idata: bytes | None = None,
    import_dir: tuple[int, int] = (0, 0),
) -> bytes:
    code_raw = (max(len(code), 1) + 511) & ~511
    sections = 1 if idata is None else 2
    idata_raw = 0 if idata is None else ((len(idata) + 511) & ~511)
    size_of_image = 0x2000 if idata is None else 0x3000
    total_size = _HEADER_SIZE + code_raw + idata_raw

    buf = bytearray(total_size)
    buf[0:2] = b"MZ"
    _PACK_U32.pack_into(buf, 0x3C, 0x80)
    buf[0x80:0x84] = b"PE\0\0"
    _PACK_COFF.pack_into(buf, 0x84, 0x8664, sections, 0, 0, 0, 240, 0x0022)
    opt = 0x98
    _PACK_OPT_STD.pack_into(buf, opt, 0x020B, 14, 0, code_raw, idata_raw, 0, 0x1000, 0x1000)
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
    # Import Directory is DataDirectory[1] at opt + 112 + 8 = opt + 120
    if import_dir[0] != 0:
        struct.pack_into("<II", buf, opt + 120, import_dir[0], import_dir[1])

    sec = opt + 240
    _PACK_SECTION.pack_into(
        buf,
        sec,
        b".text\x00\x00\x00",
        len(code),
        0x1000,
        code_raw,
        _HEADER_SIZE,
        0,
        0,
        0,
        0,
        0x60000020,
    )
    buf[_HEADER_SIZE : _HEADER_SIZE + len(code)] = code

    if idata is not None:
        idata_file_off = _HEADER_SIZE + code_raw
        _PACK_SECTION.pack_into(
            buf,
            sec + 40,
            b".idata\x00\x00",
            len(idata),
            0x2000,
            idata_raw,
            idata_file_off,
            0,
            0,
            0,
            0,
            0xC0000040,
        )
        buf[idata_file_off : idata_file_off + len(idata)] = idata

    return bytes(buf)


def generate_authored_fixture_suite(out_dir: Path) -> list[AuthoredFixtureExpectation]:
    """Write all clean-room PE32+ fixtures and return expected validation metadata."""
    out_dir.mkdir(parents=True, exist_ok=True)
    specs: list[AuthoredFixtureExpectation] = []
    for name in ("halt-loop", "divide-error", "illegal-ud2", "null-read", "unresolved-import"):
        pe_bytes, steps, substr = build_pe_fixture(name)
        pe_path = out_dir / f"sentinel-{name}.exe"
        pe_path.write_bytes(pe_bytes)
        specs.append(
            AuthoredFixtureExpectation(
                name=name,
                path=str(pe_path),
                expected_steps=steps,
                expected_exit_substring=substr,
            )
        )
    return specs


def generate_malformed_report_corpus(out_dir: Path) -> list[Path]:
    """Emit deterministic empty, truncated, corrupt, and incomplete diagnostic samples."""
    out_dir.mkdir(parents=True, exist_ok=True)
    cases = {
        "empty.log": b"",
        "corrupt_json.json": b"{broken_json: [1, 2",
        "non_object.json": b"[1, 2, 3]\n",
        "truncated_startup.log": (
            b"trace program=broken.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
            b"trace stage=parsed sections=2 entry_rva=0x1000\n"
            b"[service-enter] module=kernel32.dll symbol=\"Sleep\" status=Stub\n"
            b"xenora-startup {\"schema_version\":1,\"events\":[{\"stage\":\"parsed\n"
        ),
        "invalid_utf8.log": b"trace program=utf8.exe policy=any\nrun failed: bad bytes \xff\xfe\xfa\n",
        "orphan_leave.log": b"[service-leave] result=Ok(()) rax=0x1\n",
    }
    paths: list[Path] = []
    for fname, raw in cases.items():
        p = out_dir / fname
        p.write_bytes(raw)
        paths.append(p)
    return paths


def run_live_validation(
    xenora_bin: Path,
    work_dir: Path,
    *,
    authorized_pes: list[Path] | None = None,
) -> dict[str, Any]:
    """Execute authored PE32+ fixtures and authorized Xenora PEs to validate live output."""
    fixtures_dir = work_dir / "authored_pes"
    specs = generate_authored_fixture_suite(fixtures_dir)
    env = dict(os.environ)
    env["MTL_DEBUG_LAYER"] = "0"
    env["MTL_SHADER_VALIDATION"] = "0"
    env["XENORA_SERVICE_TRACE"] = "1"
    env["XENORA_FAULT_TRACE"] = "1"

    results: list[dict[str, Any]] = []
    passed = 0
    failed = 0

    for spec in specs:
        proc = subprocess.run(
            [
                str(xenora_bin),
                "run",
                "--pe",
                spec.path,
                "--experimental",
                "--trace",
                "--startup-report",
                "--max-steps",
                "100000",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            env=env,
            timeout=30,
            check=False,
        )
        combined = f"{proc.stdout}\n{proc.stderr}"
        m_exit = _EXIT_RE.search(combined)
        m_stop = _STOPPED_RE.search(combined)
        obs_steps = int(m_exit.group(1)) if m_exit else (int(m_stop.group(1)) if m_stop else None)
        substr_ok = spec.expected_exit_substring in combined
        steps_ok = spec.expected_steps is None or obs_steps == spec.expected_steps
        ok = substr_ok and steps_ok
        if ok:
            passed += 1
        else:
            failed += 1
        results.append(
            {
                "kind": "authored_fixture",
                "name": spec.name,
                "ok": ok,
                "observed_steps": obs_steps,
                "expected_steps": spec.expected_steps,
                "matched_marker": substr_ok,
                "expected_marker": spec.expected_exit_substring,
                "returncode": proc.returncode,
            }
        )

    for pe in authorized_pes or []:
        if not pe.is_file():
            failed += 1
            results.append({"kind": "authorized_pe", "name": pe.name, "ok": False, "error": "missing file"})
            continue
        proc = subprocess.run(
            [
                str(xenora_bin),
                "run",
                "--pe",
                str(pe),
                "--experimental",
                "--trace",
                "--startup-report",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            env=env,
            timeout=30,
            check=False,
        )
        combined = f"{proc.stdout}\n{proc.stderr}"
        has_startup = "xenora-startup " in combined and "xenora-session-compat " in combined
        if has_startup:
            passed += 1
        else:
            failed += 1
        results.append(
            {
                "kind": "authorized_pe",
                "name": pe.name,
                "ok": has_startup,
                "returncode": proc.returncode,
                "has_startup_json": has_startup,
            }
        )

    return {
        "schema_version": 1,
        "kind": "sentinel_live_validation",
        "xenora_bin": str(xenora_bin),
        "passed": passed,
        "failed": failed,
        "results": results,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_gen = sub.add_parser("generate-authored", help="emit clean-room PE32+ validation fixtures")
    p_gen.add_argument("--out-dir", type=Path, required=True)

    p_mal = sub.add_parser("generate-malformed", help="emit malformed/incomplete report test corpus")
    p_mal.add_argument("--out-dir", type=Path, required=True)

    p_live = sub.add_parser("validate-live", help="run authored + authorized PEs against xenora binary")
    p_live.add_argument("--xenora-bin", type=Path, required=True)
    p_live.add_argument("--work-dir", type=Path, required=True)
    p_live.add_argument("--authorized-pe", action="append", type=Path, default=[])
    p_live.add_argument("--json-out", type=Path, default=None)

    args = parser.parse_args(argv)
    if args.command == "generate-authored":
        specs = generate_authored_fixture_suite(args.out_dir)
        print(json.dumps([s.to_dict() for s in specs], indent=2))
        return 0
    if args.command == "generate-malformed":
        paths = generate_malformed_report_corpus(args.out_dir)
        print(json.dumps([str(p) for p in paths], indent=2))
        return 0
    if args.command == "validate-live":
        summary = run_live_validation(
            args.xenora_bin, args.work_dir, authorized_pes=args.authorized_pe
        )
        rendered = json.dumps(summary, indent=2, sort_keys=True)
        if args.json_out:
            args.json_out.parent.mkdir(parents=True, exist_ok=True)
            args.json_out.write_text(rendered + "\n", encoding="utf-8")
        else:
            print(rendered)
        return 0 if summary["failed"] == 0 else 1
    return 2


if __name__ == "__main__":
    sys.exit(main())
