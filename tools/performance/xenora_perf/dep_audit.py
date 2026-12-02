# SPDX-License-Identifier: GPL-3.0-or-later
"""Workspace Cargo dependency, Mach-O linkage, and startup footprint auditor."""

from __future__ import annotations

import json
from pathlib import Path
import subprocess
from typing import Any

from .metrics import run_measured


def _run_text(argv: list[str], cwd: Path) -> str:
    res = subprocess.run(argv, cwd=str(cwd), capture_output=True, text=True, check=True)
    return res.stdout


def parse_otool_libraries(otool_output: str) -> list[str]:
    """Extract linked dylib/framework paths from `otool -L` output."""
    libs: list[str] = []
    for line in otool_output.splitlines()[1:]:
        stripped = line.strip()
        if not stripped:
            continue
        libs.append(stripped.split(" (", 1)[0])
    return libs


def _transitive_deps(
    root_id: str,
    nodes_by_id: dict[str, dict[str, Any]],
    pkg_names: dict[str, str],
) -> list[str]:
    seen: set[str] = set()
    stack = list(nodes_by_id[root_id]["dependencies"])
    while stack:
        dep_id = stack.pop()
        if dep_id in seen:
            continue
        seen.add(dep_id)
        if dep_id in nodes_by_id:
            stack.extend(nodes_by_id[dep_id]["dependencies"])
    return sorted(pkg_names[d] for d in seen if d in pkg_names)


def audit_dependencies(repo_root: Path) -> dict[str, Any]:
    """Inspect Cargo dependency graph and native Mach-O binaries for avoidable weight."""
    raw = _run_text(["cargo", "metadata", "--format-version", "1", "--locked"], cwd=repo_root)
    meta = json.loads(raw)
    pkg_by_id = {p["id"]: p for p in meta["packages"]}
    pkg_names = {pid: p["name"] for pid, p in pkg_by_id.items()}
    nodes_by_id = {n["id"]: n for n in meta["resolve"]["nodes"]}
    workspace_ids = set(meta["workspace_members"])

    crate_reports: list[dict[str, Any]] = []
    for pid in sorted(workspace_ids, key=lambda x: pkg_names[x]):
        pkg = pkg_by_id[pid]
        trans = _transitive_deps(pid, nodes_by_id, pkg_names)
        external = [name for name in trans if not name.startswith("xenora")]
        apple_objc = [name for name in external if name.startswith("objc2") or name == "block2"]
        crate_reports.append(
            {
                "crate": pkg["name"],
                "manifest_path": str(Path(pkg["manifest_path"]).relative_to(repo_root)),
                "direct_dependencies": sorted(d["name"] for d in pkg["dependencies"]),
                "transitive_count": len(trans),
                "external_dependencies": external,
                "apple_objc_dependencies": apple_objc,
            }
        )

    binary_candidates = [
        ("xenora", repo_root / "target/release/xenora", ["info"]),
        ("xenora-bench", repo_root / "target/release/xenora-bench", ["--help"]),
        ("xenora-pe-session", repo_root / "target/release/xenora-pe-session", ["--invalid"]),
        ("xenora-session", repo_root / "target/release/xenora-session", ["--invalid"]),
        ("xenora-acceptance", repo_root / "target/release/xenora-acceptance", ["unknown"]),
    ]

    binaries: list[dict[str, Any]] = []
    for label, path, probe_args in binary_candidates:
        if not path.is_file():
            continue
        archs = _run_text(["lipo", "-archs", str(path)], cwd=repo_root).strip().split()
        libs = parse_otool_libraries(_run_text(["otool", "-L", str(path)], cwd=repo_root))
        heavy_frameworks = [
            lib
            for lib in libs
            if any(
                fw in lib
                for fw in (
                    "AppKit.framework",
                    "Metal.framework",
                    "QuartzCore.framework",
                    "AudioToolbox.framework",
                    "Foundation.framework",
                    "CoreFoundation.framework",
                    "libiconv",
                )
            )
        ]
        sample = run_measured([str(path), *probe_args], cwd=repo_root)
        binaries.append(
            {
                "name": label,
                "path": str(path.relative_to(repo_root)),
                "size_bytes": path.stat().st_size,
                "archs": archs,
                "arm64_native": "arm64" in archs or "arm64e" in archs,
                "linked_libraries_count": len(libs),
                "heavy_apple_frameworks": heavy_frameworks,
                "probe_wall_ms": round(sample.wall_seconds * 1e3, 3),
                "probe_peak_rss_kib": round(sample.peak_rss_bytes / 1024.0, 1),
            }
        )

    findings: list[dict[str, str]] = [
        {
            "crate": "xenora (crates/cli)",
            "dependency": "objc2-app-kit, objc2-core-foundation, objc2-foundation, xenora-metal",
            "impact": (
                "Unconditionally links AppKit, QuartzCore, Metal, Foundation, CoreFoundation, "
                "and AudioToolbox (via xenora-loader -> xenora-audio) into every headless CLI "
                "invocation (`info`, `inspect`, `probe`, `imports`, headless `run`), inflating "
                "binary size and dyld startup RSS."
            ),
            "recommendation": (
                "Gate GUI/window presentation behind an optional Cargo feature or separate binary "
                "and split `xenora-xtre` shared runtime helpers out of `crates/cli`."
            ),
        },
        {
            "crate": "xenora-loader (crates/loader)",
            "dependency": "xenora-audio, xenora-xaudio2",
            "impact": (
                "Pulls AudioToolbox and libiconv linkage into all loader consumers, including "
                "headless CPU/DBT benchmarks and static PE probing tools."
            ),
            "recommendation": (
                "Make native audio backend linkage optional behind a feature flag when running "
                "headless or static-analysis subcommands."
            ),
        },
        {
            "crate": "xenora-xtre (crates/xtre)",
            "dependency": "xenora (crates/cli)",
            "impact": (
                "Depends on the full CLI package (including AppKit) rather than a slim runtime "
                "library, forcing downstream binaries such as `xenora-acceptance` to link AppKit."
            ),
            "recommendation": (
                "Move shared hosted-graphics / session helpers into a dedicated library crate "
                "without AppKit window dependencies."
            ),
        },
    ]

    return {
        "schema_version": 1,
        "workspace_crates": len(crate_reports),
        "total_resolved_packages": len(meta["packages"]),
        "crates": crate_reports,
        "binaries": binaries,
        "findings": findings,
    }
