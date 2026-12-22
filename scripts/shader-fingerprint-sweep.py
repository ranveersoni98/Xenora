#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Before/after shader corpus sweep.

Compiles every shader in a capture/fixture directory through the public
``xenora_shader`` API and records both the *outcome* (ok or error) and an
output *fingerprint*: the SHA-256 of the emitted MSL, IR and disassembly.
Counts alone hide a wrong accept, so a shader that still compiles but emits
different code is reported as ``output-changed``, not as unchanged.

The previous run is a JSON baseline. Compared against it, each shader is
classified as:

  regression       baseline compiled, current run fails
  output-changed   both compile, fingerprints differ
  fixed            baseline failed, current run compiles
  still-failing    both fail, but with a different error
  unchanged        same outcome and, when ok, the same fingerprint
  new              not present in the baseline
  removed          present in the baseline, absent from the corpus

Exit status is nonzero when any regression is found (or, with ``--strict``,
when any output-changed shader is found too).

The helper that links ``xenora_shader`` is generated in a temporary
directory and built once with Cargo; the sweep itself is this script.

Usage:
  scripts/shader-fingerprint-sweep.py [OPTIONS] [CORPUS ...]

  CORPUS defaults to fixtures/rdna2. Each corpus may be a shader file or a
  directory searched recursively for shader-like suffixes.

  scripts/shader-fingerprint-sweep.py --dry-run
  scripts/shader-fingerprint-sweep.py --update-baseline
  scripts/shader-fingerprint-sweep.py --json --baseline before.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

ARCHITECTURE = "gfx1030"
DEFAULT_CORPUS = "fixtures/rdna2"
DEFAULT_BASELINE = Path("artifacts/shader-fingerprint-baseline.json")
SHADER_SUFFIXES = {".bin", ".spv", ".dxil", ".rdx", ".shader"}

# Reads one shader path, prints a one-line header and then the raw MSL, IR and
# disassembly bytes. Length-prefixing avoids any escaping and lets this script
# hash the exact emitted texts.
HELPER_SOURCE = r"""
use std::io::{self, Write};

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: shader-fingerprint-helper <shader>");
        std::process::exit(2);
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            println!("ERR read: {error}");
            return;
        }
    };
    match xenora_shader::compile(xenora_shader::Architecture::Gfx1030, &bytes) {
        Ok(shader) => {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            writeln!(
                out,
                "OK {} {} {}",
                shader.msl.len(),
                shader.ir.len(),
                shader.disassembly.len()
            )
            .unwrap();
            out.write_all(shader.msl.as_bytes()).unwrap();
            out.write_all(shader.ir.as_bytes()).unwrap();
            out.write_all(shader.disassembly.as_bytes()).unwrap();
        }
        Err(error) => {
            println!("ERR {}", error.to_string().replace('\n', " "));
        }
    }
}
"""

STATUS_ORDER = (
    "regression",
    "output-changed",
    "still-failing",
    "removed",
    "fixed",
    "new",
    "unchanged",
)


def repository_root() -> Path:
    return Path(__file__).resolve().parent.parent


def find_shaders(targets: list[str], root: Path) -> list[Path]:
    found: list[Path] = []
    for target in targets:
        path = Path(target)
        if not path.exists():
            raise SystemExit(f"shader-fingerprint-sweep: no such corpus path: {target}")
        if path.is_file():
            found.append(path)
            continue
        for candidate in sorted(path.rglob("*")):
            if candidate.is_file() and candidate.suffix.lower() in SHADER_SUFFIXES:
                found.append(candidate)
    seen: set[Path] = set()
    unique: list[Path] = []
    for path in found:
        resolved = path.resolve()
        if resolved not in seen:
            seen.add(resolved)
            unique.append(path)
    return unique


def display_path(path: Path, root: Path) -> str:
    try:
        return str(path.resolve().relative_to(root))
    except ValueError:
        return str(path)


def build_helper(root: Path, target_dir: Path) -> Path:
    # A stable source path lets Cargo reuse the helper build between runs.
    work = target_dir / "shader-fingerprint-sweep" / "helper"
    (work / "src").mkdir(parents=True, exist_ok=True)
    manifest = (
        "[package]\n"
        'name = "shader-fingerprint-helper"\n'
        'version = "0.0.0"\n'
        'edition = "2021"\n'
        "\n"
        "[dependencies]\n"
        f"xenora-shader = {{ path = {json.dumps(str(root / 'crates' / 'shader'))} }}\n"
        "\n"
        "[workspace]\n"
    )
    (work / "Cargo.toml").write_text(manifest, encoding="utf-8")
    (work / "src" / "main.rs").write_text(HELPER_SOURCE, encoding="utf-8")
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    command = [
        "cargo",
        "build",
        "--quiet",
        "--manifest-path",
        str(work / "Cargo.toml"),
    ]
    result = subprocess.run(command, env=env)
    if result.returncode != 0:
        raise SystemExit(
            "shader-fingerprint-sweep: failed to build the xenora_shader helper"
        )
    binary = target_dir / "debug" / "shader-fingerprint-helper"
    if not binary.is_file():
        raise SystemExit(f"shader-fingerprint-sweep: helper binary missing at {binary}")
    return binary


def compile_shader(helper: Path, shader: Path) -> dict:
    result = subprocess.run(
        [str(helper), str(shader)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if result.returncode != 0:
        message = result.stderr.decode("utf-8", "replace").strip()
        return {
            "outcome": "error",
            "error": f"helper exit {result.returncode}: {message}",
        }
    header, _, payload = result.stdout.partition(b"\n")
    text_header = header.decode("utf-8", "replace")
    if text_header.startswith("ERR "):
        return {"outcome": "error", "error": text_header[4:]}
    fields = text_header.split()
    if len(fields) != 4 or fields[0] != "OK":
        return {"outcome": "error", "error": f"malformed helper output: {text_header}"}
    msl_len, ir_len, disassembly_len = (int(field) for field in fields[1:])
    expected = msl_len + ir_len + disassembly_len
    if len(payload) != expected:
        return {
            "outcome": "error",
            "error": f"truncated helper output: {len(payload)} of {expected} bytes",
        }
    digest = hashlib.sha256()
    digest.update(payload[:msl_len])
    digest.update(b"\0")
    digest.update(payload[msl_len : msl_len + ir_len])
    digest.update(b"\0")
    digest.update(payload[msl_len + ir_len :])
    return {
        "outcome": "ok",
        "fingerprint": digest.hexdigest(),
        "msl_bytes": msl_len,
        "ir_bytes": ir_len,
        "disassembly_bytes": disassembly_len,
    }


def classify(baseline: dict | None, current: dict) -> str:
    if baseline is None:
        return "new"
    before = baseline.get("outcome")
    after = current.get("outcome")
    if before == "ok" and after == "error":
        return "regression"
    if before == "error" and after == "ok":
        return "fixed"
    if before == "ok" and after == "ok":
        if baseline.get("fingerprint") == current.get("fingerprint"):
            return "unchanged"
        return "output-changed"
    if baseline.get("error") == current.get("error"):
        return "unchanged"
    return "still-failing"


def summarize(results: list[dict]) -> dict[str, int]:
    summary = {status: 0 for status in STATUS_ORDER}
    for result in results:
        summary[result["status"]] += 1
    summary["total"] = len(results)
    return summary


def outcome_label(entry: dict | None) -> str:
    if entry is None:
        return "-"
    if entry.get("outcome") == "ok":
        return "ok:" + str(entry.get("fingerprint", ""))[:12]
    return "error"


def print_table(results: list[dict]) -> None:
    status_width = max([len("status")] + [len(r["status"]) for r in results])
    shader_width = min(
        72, max([len("shader")] + [len(r["shader"]) for r in results])
    )
    print(
        f"{'status'.ljust(status_width)}  "
        f"{'shader'.ljust(shader_width)}  "
        f"{'baseline'.ljust(18)}  current"
    )
    for result in results:
        shader = result["shader"]
        if len(shader) > shader_width:
            shader = "..." + shader[-(shader_width - 3) :]
        baseline = outcome_label(result.get("baseline"))
        current = outcome_label(result.get("current"))
        print(
            f"{result['status'].ljust(status_width)}  "
            f"{shader.ljust(shader_width)}  "
            f"{baseline.ljust(18)}  {current}"
        )


def load_baseline(path: Path) -> dict[str, dict]:
    if not path.is_file():
        return {}
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise SystemExit(f"shader-fingerprint-sweep: cannot read baseline {path}: {error}")
    entries = document.get("entries")
    if not isinstance(entries, dict):
        raise SystemExit(
            f"shader-fingerprint-sweep: baseline {path} has no entries object"
        )
    return entries


def write_baseline(path: Path, entries: dict[str, dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    document = {
        "version": 1,
        "architecture": ARCHITECTURE,
        "entries": dict(sorted(entries.items())),
    }
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(
        json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    os.replace(temporary, path)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Before/after shader corpus sweep with output fingerprints.",
        epilog=(
            "Exit status is nonzero when a shader regresses "
            "(or, with --strict, when an output fingerprint changes)."
        ),
    )
    parser.add_argument(
        "corpus",
        nargs="*",
        default=[DEFAULT_CORPUS],
        help=f"shader file or directory (default: {DEFAULT_CORPUS})",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=DEFAULT_BASELINE,
        help=f"previous sweep to compare against (default: {DEFAULT_BASELINE})",
    )
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="write the current sweep to --baseline after reporting",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="list the shaders and their baseline status without compiling",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="also exit nonzero on output-changed shaders",
    )
    parser.add_argument(
        "--json", action="store_true", help="emit the sweep as JSON"
    )
    parser.add_argument(
        "--target-dir",
        type=Path,
        default=None,
        help="Cargo target directory for the helper (default: <repo>/target)",
    )
    parser.add_argument(
        "--helper",
        type=Path,
        default=None,
        help="reuse an already built shader-fingerprint-helper binary",
    )
    args = parser.parse_args(argv)

    root = repository_root()
    shaders = find_shaders(args.corpus, root)
    baseline = load_baseline(args.baseline)

    if args.dry_run:
        results = []
        for shader in shaders:
            name = display_path(shader, root)
            prior = baseline.get(name)
            results.append(
                {
                    "shader": name,
                    "status": "new" if prior is None else "baseline",
                    "baseline": prior,
                    "current": None,
                }
            )
        if args.json:
            print(
                json.dumps(
                    {
                        "architecture": ARCHITECTURE,
                        "dry_run": True,
                        "baseline": str(args.baseline),
                        "results": results,
                    },
                    indent=2,
                    sort_keys=True,
                )
            )
        else:
            print(
                f"dry run: {len(shaders)} shader(s) from "
                f"{', '.join(args.corpus)}; baseline {args.baseline}"
            )
            print_table(results)
        return 0

    if args.helper is not None:
        helper = args.helper.resolve()
        if not helper.is_file():
            raise SystemExit(f"shader-fingerprint-sweep: helper not found: {helper}")
    else:
        target_dir = (args.target_dir or root / "target").resolve()
        helper = build_helper(root, target_dir)

    entries: dict[str, dict] = {}
    results = []
    for shader in shaders:
        name = display_path(shader, root)
        current = compile_shader(helper, shader)
        entries[name] = current
        prior = baseline.get(name)
        results.append(
            {
                "shader": name,
                "status": classify(prior, current),
                "baseline": prior,
                "current": current,
            }
        )
    for name in sorted(baseline):
        if name not in entries:
            results.append(
                {
                    "shader": name,
                    "status": "removed",
                    "baseline": baseline[name],
                    "current": None,
                }
            )

    summary = summarize(results)
    if args.json:
        print(
            json.dumps(
                {
                    "architecture": ARCHITECTURE,
                    "baseline": str(args.baseline),
                    "summary": summary,
                    "results": results,
                },
                indent=2,
                sort_keys=True,
            )
        )
    else:
        print_table(results)
        counts = ", ".join(
            f"{summary[status]} {status}"
            for status in STATUS_ORDER
            if summary[status]
        )
        print(f"{summary['total']} shader(s): {counts or 'no changes'}")

    if args.update_baseline:
        write_baseline(args.baseline, entries)
        if not args.json:
            print(f"baseline updated: {args.baseline}")

    if summary["regression"]:
        return 1
    if args.strict and summary["output-changed"]:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
