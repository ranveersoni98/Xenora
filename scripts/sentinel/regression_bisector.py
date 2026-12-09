#!/usr/bin/env python3
"""Reproducible local regression bisector over isolated git worktrees.

Each candidate revision is checked out into a fresh detached worktree under
a temporary directory — the caller's worktree and its local modifications
are never touched. A revision is classified good (command exits 0), bad
(command exits with --bad-exit, default 1), build-failure (optional build
command fails), or skip (timeout, or explicit --skip membership). Results
and every classification are written as versioned JSON.
"""
import argparse
import json
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path


def classify(exit_code, bad_exit=1):
    return "good" if exit_code == 0 else "bad" if exit_code == bad_exit else "skip"


def run_in_worktree(repo, revision, command, build_command=None, timeout=600):
    with tempfile.TemporaryDirectory(prefix="xenora-bisect-") as tmp:
        worktree = Path(tmp) / "wt"
        added = subprocess.run(
            ["git", "-C", str(repo), "worktree", "add", "--detach", str(worktree), revision],
            capture_output=True, text=True, timeout=timeout)
        if added.returncode != 0:
            return "skip", "worktree-add-failed"
        try:
            if build_command:
                built = subprocess.run(build_command, cwd=worktree, shell=True,
                                       capture_output=True, text=True, timeout=timeout)
                if built.returncode != 0:
                    return "build-failure", f"build exit {built.returncode}"
            ran = subprocess.run(command, cwd=worktree, shell=True,
                                 capture_output=True, text=True, timeout=timeout)
            return classify(ran.returncode), f"exit {ran.returncode}"
        except subprocess.TimeoutExpired:
            return "skip", f"timeout after {timeout}s"
        finally:
            subprocess.run(["git", "-C", str(repo), "worktree", "remove", "--force", str(worktree)],
                           capture_output=True, timeout=60)


def bisect(revisions, runner, good, bad):
    """Binary-search revisions[good..bad]; runner(rev)->(classification, detail)."""
    results = {}

    def run(index):
        if index not in results:
            results[index] = runner(revisions[index])
        return results[index][0]

    if run(good) != "good":
        raise ValueError(f"known-good revision classified {results[good][0]}")
    if run(bad) != "bad":
        raise ValueError(f"known-bad revision classified {results[bad][0]}")
    lo, hi = good, bad
    while hi - lo > 1:
        mid = (lo + hi) // 2
        verdict = run(mid)
        if verdict == "good":
            lo = mid
        elif verdict == "bad":
            hi = mid
        # skip/build-failure: leave the window unchanged but avoid stalling
        # on the same midpoint by probing the next candidate.
        else:
            probe = mid + 1
            while probe < hi and run(probe) in ("skip", "build-failure"):
                probe += 1
            if probe >= hi:
                break
            if run(probe) == "good":
                lo = probe
            else:
                hi = probe
    return {
        "schema_version": 1,
        "first_bad_index": hi,
        "first_bad_revision": revisions[hi],
        "results": {
            revisions[i]: {"classification": c, "detail": d}
            for i, (c, d) in sorted(results.items())
        },
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--good", required=True, help="known-good revision")
    parser.add_argument("--bad", required=True, help="known-bad revision")
    parser.add_argument("--command", required=True, help="validation command (exit 0 = good)")
    parser.add_argument("--build-command", help="optional build command; failure classifies build-failure")
    parser.add_argument("--timeout", type=int, default=600)
    parser.add_argument("--skip", action="append", default=[], help="revision to always skip (repeatable)")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    revs = subprocess.run(
        ["git", "-C", str(args.repo), "rev-list", "--reverse", f"{args.good}..{args.bad}"],
        capture_output=True, text=True, check=True).stdout.splitlines()
    revisions = [args.good] + revs
    bad_index = len(revisions) - 1

    def runner(revision):
        if revision in args.skip:
            return "skip", "explicit --skip"
        return run_in_worktree(args.repo, revision, args.command, args.build_command, args.timeout)

    report = bisect(revisions, runner, 0, bad_index)
    args.output.write_text(json.dumps(report, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    print(f"first bad: {report['first_bad_revision']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
