# SPDX-License-Identifier: GPL-3.0-or-later
"""Deterministic unit & isolated-worktree Git bisection tests for Phase 2."""

from __future__ import annotations

import json
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parents[1]
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

import bisector


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    ).stdout.strip()


def _commit_file(repo: Path, rel: str, content: str, msg: str) -> str:
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")
    _git(repo, "add", rel)
    _git(repo, "commit", "-q", "-m", msg)
    return _git(repo, "rev-parse", "HEAD")


class BisectorTests(unittest.TestCase):
    def test_criteria_evaluation_handles_stages_steps_reasons_and_malformed(self) -> None:
        good_out = (
            "trace stage=parsed sections=2 entry_rva=0x1000\n"
            "trace stage=imports_bound bound_imports=3\n"
            "trace stage=exit entry_steps=42 exit=ProcessExit(0)\n"
            'xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"entry_returned","completed":true}],"outcome":{"kind":"guest_exit","guest_status":0}}\n'
        )
        bad_out = (
            "trace stage=parsed sections=2 entry_rva=0x1000\n"
            "trace stage=exit entry_steps=5 exit=MemoryFault(UnmappedAddress(16))\n"
            'xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":\n'
        )
        crit = bisector.CriteriaSpec(
            expect_exit_code=0,
            expect_guest_status=0,
            expect_outcome_kind="guest_exit",
            expect_exit_reason="ProcessExit(0)",
            min_steps=10,
            require_stages=("parsed", "imports_bound", "entry_returned"),
            forbid_patterns=("MemoryFault",),
        )
        self.assertTrue(bisector.evaluate_criteria(good_out, 0, crit).passed)
        bad_obs = bisector.evaluate_criteria(bad_out, 125, crit)
        self.assertFalse(bad_obs.passed)
        self.assertGreaterEqual(len(bad_obs.reasons), 5)

    def test_isolated_git_bisection_build_cache_skip_and_cleanup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            _git(repo, "init", "-q")
            _git(repo, "config", "user.name", "Test")
            _git(repo, "config", "user.email", "test@example.com")

            pe = root / "dummy.exe"
            pe.write_bytes(b"MZ")
            cache_dir = root / "build-cache"

            # Build script compiles `state.txt` into executable `out/fake_xenora`
            build_script = (
                "import pathlib, sys\n"
                "state = pathlib.Path('state.txt').read_text().strip()\n"
                "if state == 'broken_build': sys.exit(1)\n"
                "out = pathlib.Path('out/fake_xenora')\n"
                "out.parent.mkdir(parents=True, exist_ok=True)\n"
                "steps = 100 if state == 'ok' else 7\n"
                "exit_r = 'ProcessExit(0)' if state == 'ok' else 'IllegalInstruction(0xff)'\n"
                "rc = 0 if state == 'ok' else 125\n"
                "out.write_text(f'#!/usr/bin/env python3\\nimport sys\\n'"
                "f'print(\"trace stage=parsed sections=1 entry_rva=0x1000\")\\n'"
                "f'print(\"trace stage=exit entry_steps={steps} exit={exit_r}\")\\n'"
                "f'sys.exit({rc})\\n')\n"
                "out.chmod(0o755)\n"
            )
            _commit_file(repo, "build.py", build_script, "init build")
            c_good = _commit_file(repo, "state.txt", "ok", "c1: good baseline")
            _commit_file(repo, "notes.txt", "v2", "c2: still good")
            _commit_file(repo, "state.txt", "broken_build", "c3: temporarily unbuildable")
            c_first_bad = _commit_file(repo, "state.txt", "regressed", "c4: introduces illegal insn")
            c_bad = _commit_file(repo, "notes.txt", "v5", "c5: still regressed")

            # Dirty uncommitted file in primary working tree must stay untouched!
            dirty_file = repo / "dirty_uncommitted.txt"
            dirty_file.write_text("keep-me-intact", encoding="utf-8")
            head_before = _git(repo, "rev-parse", "HEAD")

            crit = bisector.CriteriaSpec(expect_exit_code=0, min_steps=50, expect_exit_reason="ProcessExit(0)")
            res = bisector.run_bisection(
                repo,
                c_good,
                c_bad,
                pe_path=pe,
                build_cmd=[sys.executable, "build.py"],
                bin_relpath="out/fake_xenora",
                criteria=crit,
                cache_dir=cache_dir,
                skip_build_error=True,
                trace_env=False,
            )

            self.assertEqual(res.first_bad_commit, c_first_bad)
            self.assertEqual(res.cache_hits, 0)
            self.assertTrue(any(e.verdict == "skip" for e in res.evaluations))
            self.assertEqual(_git(repo, "rev-parse", "HEAD"), head_before)
            self.assertEqual(dirty_file.read_text(encoding="utf-8"), "keep-me-intact")

            # Verify zero lingering temporary worktrees
            wt_list = _git(repo, "worktree", "list", "--porcelain")
            self.assertEqual(wt_list.count("worktree "), 1)

            # Second run must hit build cache for all evaluated commits!
            json_out = root / "bisect.json"
            md_out = root / "bisect.md"
            rc = bisector.main(
                [
                    "bisect",
                    "--repo",
                    str(repo),
                    "--good",
                    c_good,
                    "--bad",
                    c_bad,
                    "--pe",
                    str(pe),
                    "--build-cmd",
                    f"{shlex.quote(sys.executable)} build.py",
                    "--bin-relpath",
                    "out/fake_xenora",
                    "--cache-dir",
                    str(cache_dir),
                    "--expect-exit-code",
                    "0",
                    "--min-steps",
                    "50",
                    "--json-out",
                    str(json_out),
                    "--md-out",
                    str(md_out),
                ]
            )
            self.assertEqual(rc, 0)
            doc = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(doc["first_bad_commit"], c_first_bad)
            self.assertGreater(doc["cache_hits"], 0)
            self.assertIn(c_first_bad[:10], md_out.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
