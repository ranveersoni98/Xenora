#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unified entrypoint for Operation SENTINEL tools under `tools/sentinel/`."""

from __future__ import annotations

import importlib
from pathlib import Path
import sys
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parent
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

_MODULES = {
    "compare": ("compare_cli", "Execution comparison & historical snapshots (Phase 1)"),
    "bisect": ("bisector", "Isolated-worktree Git commit bisector (Phase 2)"),
    "crash": ("crash_intel", "Crash & startup failure clustering (Phase 3)"),
    "dashboard": ("dashboard", "Standalone HTML compatibility dashboard (Phase 4)"),
    "validate": ("validation", "Authored PE32+ fixtures & live validator (Phase 5)"),
}


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in {"-h", "--help"}:
        print("usage: sentinel.py <command> [args...]\n\navailable commands:")
        for cmd, (mod_name, desc) in _MODULES.items():
            present = "available" if (TOOLS_SENTINEL / f"{mod_name}.py").is_file() else "not installed"
            print(f"  {cmd:10s} [{present}]  {desc}")
        print("  selftest   [available]  Run all present unit tests under tools/sentinel/tests")
        return 0

    cmd, rest = args[0], args[1:]
    if cmd == "selftest":
        suite = unittest.defaultTestLoader.discover(str(TOOLS_SENTINEL / "tests"))
        res = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if res.wasSuccessful() else 1

    if cmd not in _MODULES:
        print(f"sentinel: unknown command {cmd!r}", file=sys.stderr)
        return 2

    mod_name, _ = _MODULES[cmd]
    if not (TOOLS_SENTINEL / f"{mod_name}.py").is_file():
        print(
            f"sentinel: module {mod_name}.py is not present in {TOOLS_SENTINEL}; install/merge its PR first",
            file=sys.stderr,
        )
        return 2

    mod = importlib.import_module(mod_name)
    return int(mod.main(rest))


if __name__ == "__main__":
    sys.exit(main())
