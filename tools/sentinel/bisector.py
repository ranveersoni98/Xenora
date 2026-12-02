#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation SENTINEL Phase 2: isolated Git commit regression bisector with build caching."""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable

_DEFAULT_CACHE_DIR = Path.home() / ".cache" / "xenora-sentinel" / "builds"
_STAGE_EXIT_RE = re.compile(r"^trace stage=exit entry_steps=(\d+) exit=(.+)$", re.M)
_STOPPED_STEPS_RE = re.compile(r"the program stopped without exiting after (\d+) entry steps:\s*(.+)$", re.M)
_TRACE_STAGE_RE = re.compile(r"^trace stage=([a-z_]+)\b", re.M)
_TRAILING_RAX_RE = re.compile(r"^(.*?)\s+rax=0x[0-9a-fA-F]+\s*$")


@dataclass(frozen=True)
class CriteriaSpec:
    """Configurable pass/fail criteria for evaluating a Xenora execution during bisection."""

    expect_exit_code: int | None = None
    expect_guest_status: int | None = None
    expect_outcome_kind: str | None = None
    expect_exit_reason: str | None = None
    min_steps: int | None = None
    max_steps: int | None = None
    require_stages: tuple[str, ...] = ()
    require_patterns: tuple[str, ...] = ()
    forbid_patterns: tuple[str, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class EvalObservation:
    """Parsed execution telemetry extracted from running one candidate binary."""

    returncode: int
    guest_instructions: int | None
    termination_reason: str | None
    outcome_kind: str | None
    guest_status: int | None
    observed_stages: tuple[str, ...]
    passed: bool
    reasons: tuple[str, ...]


@dataclass(frozen=True)
class CommitEvaluation:
    """Record of building and evaluating one Git commit inside an isolated worktree."""

    commit: str
    tree_oid: str
    subject: str
    verdict: str  # "good" | "bad" | "skip"
    cache_hit: bool
    build_ms: float
    eval_ms: float
    returncode: int | None = None
    guest_instructions: int | None = None
    termination_reason: str | None = None
    outcome_kind: str | None = None
    observed_stages: list[str] = field(default_factory=list)
    reasons: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class BisectionResult:
    """Complete result of an isolated commit bisection run."""

    schema_version: int
    repo_root: str
    good_commit: str
    bad_commit: str
    first_bad_commit: str | None
    first_bad_subject: str | None
    last_good_commit: str | None
    ambiguous_commits: list[str]
    total_commits_in_range: int
    evaluated_commits: int
    cache_hits: int
    criteria: dict[str, Any]
    evaluations: list[CommitEvaluation]

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "kind": "sentinel_bisection_result",
            "repo_root": self.repo_root,
            "good_commit": self.good_commit,
            "bad_commit": self.bad_commit,
            "first_bad_commit": self.first_bad_commit,
            "first_bad_subject": self.first_bad_subject,
            "last_good_commit": self.last_good_commit,
            "ambiguous_commits": list(self.ambiguous_commits),
            "total_commits_in_range": self.total_commits_in_range,
            "evaluated_commits": self.evaluated_commits,
            "cache_hits": self.cache_hits,
            "criteria": self.criteria,
            "evaluations": [e.to_dict() for e in self.evaluations],
        }


def _git(repo_root: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(repo_root), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        errors="replace",
        check=check,
    )


def _extract_last_json_prefixed(output: str, prefix: str) -> dict[str, Any] | None:
    found: dict[str, Any] | None = None
    for raw in output.splitlines():
        line = raw.strip()
        if line.startswith(prefix):
            try:
                parsed = json.loads(line[len(prefix) :].strip())
                if isinstance(parsed, dict):
                    found = parsed
            except json.JSONDecodeError:
                pass
    return found


def parse_trace_summary(output: str) -> dict[str, Any]:
    """Extract guest steps, termination reason, outcome, and stages from Xenora output."""
    steps: int | None = None
    term_reason: str | None = None
    outcome_kind: str | None = None
    guest_status: int | None = None
    stages: list[str] = []
    seen_stages: set[str] = set()

    def _add_stage(name: str) -> None:
        if name not in seen_stages:
            seen_stages.add(name)
            stages.append(name)

    for m in _TRACE_STAGE_RE.finditer(output):
        st = m.group(1)
        if st == "entry":
            _add_stage("entry_started")
        elif st == "framebuffer":
            _add_stage("framebuffer_verified")
        elif st != "exit":
            _add_stage(st)

    exit_matches = list(_STAGE_EXIT_RE.finditer(output))
    if exit_matches:
        last = exit_matches[-1]
        steps = int(last.group(1))
        raw_exit = last.group(2).strip()
        m_rax = _TRAILING_RAX_RE.match(raw_exit)
        term_reason = m_rax.group(1).strip() if m_rax else raw_exit
        _add_stage("exit")
    elif m_stop := _STOPPED_STEPS_RE.search(output):
        steps = int(m_stop.group(1))
        term_reason = m_stop.group(2).strip()

    startup_doc = _extract_last_json_prefixed(output, "xenora-startup ")
    if startup_doc:
        for ev in startup_doc.get("events", []):
            if isinstance(ev, dict) and ev.get("completed") and "stage" in ev:
                _add_stage(str(ev["stage"]))
        outcome = startup_doc.get("outcome")
        if isinstance(outcome, dict):
            if outcome.get("kind") is not None:
                outcome_kind = str(outcome["kind"])
            if outcome.get("guest_status") is not None:
                guest_status = int(outcome["guest_status"])

    return {
        "guest_instructions": steps,
        "termination_reason": term_reason,
        "outcome_kind": outcome_kind,
        "guest_status": guest_status,
        "observed_stages": tuple(stages),
    }


def evaluate_criteria(output: str, returncode: int, criteria: CriteriaSpec) -> EvalObservation:
    """Check whether one captured execution satisfies all configured success criteria."""
    parsed = parse_trace_summary(output)
    steps: int | None = parsed["guest_instructions"]
    term: str | None = parsed["termination_reason"]
    outcome_kind: str | None = parsed["outcome_kind"]
    guest_status: int | None = parsed["guest_status"]
    stages: tuple[str, ...] = parsed["observed_stages"]
    reasons: list[str] = []

    if criteria.expect_exit_code is not None and returncode != criteria.expect_exit_code:
        reasons.append(f"exit_code {returncode} != expected {criteria.expect_exit_code}")

    if criteria.expect_guest_status is not None and guest_status != criteria.expect_guest_status:
        reasons.append(f"guest_status {guest_status} != expected {criteria.expect_guest_status}")

    if criteria.expect_outcome_kind is not None and outcome_kind != criteria.expect_outcome_kind:
        reasons.append(f"outcome_kind {outcome_kind!r} != expected {criteria.expect_outcome_kind!r}")

    if criteria.expect_exit_reason is not None:
        if term is None or criteria.expect_exit_reason not in term:
            reasons.append(
                f"termination_reason {term!r} does not contain {criteria.expect_exit_reason!r}"
            )

    if criteria.min_steps is not None and (steps is None or steps < criteria.min_steps):
        reasons.append(f"guest_instructions {steps} < min_steps {criteria.min_steps}")

    if criteria.max_steps is not None and (steps is None or steps > criteria.max_steps):
        reasons.append(f"guest_instructions {steps} > max_steps {criteria.max_steps}")

    for req_stage in criteria.require_stages:
        if req_stage not in stages:
            reasons.append(f"missing required stage {req_stage!r} (observed={list(stages)})")

    for pat in criteria.require_patterns:
        if not re.search(pat, output, re.M):
            reasons.append(f"output missing required pattern {pat!r}")

    for pat in criteria.forbid_patterns:
        if re.search(pat, output, re.M):
            reasons.append(f"output matched forbidden pattern {pat!r}")

    return EvalObservation(
        returncode=returncode,
        guest_instructions=steps,
        termination_reason=term,
        outcome_kind=outcome_kind,
        guest_status=guest_status,
        observed_stages=stages,
        passed=not reasons,
        reasons=tuple(reasons),
    )


def compute_build_cache_key(
    tree_oid: str,
    build_cmd: list[str],
    bin_relpath: str,
    toolchain_tag: str = "",
) -> str:
    """Compute a deterministic cache key from tree OID, build command, binary path, and toolchain."""
    h = hashlib.sha256()
    h.update(tree_oid.encode("utf-8"))
    h.update(b"\0")
    h.update("\0".join(build_cmd).encode("utf-8"))
    h.update(b"\0")
    h.update(bin_relpath.encode("utf-8"))
    h.update(b"\0")
    h.update(toolchain_tag.encode("utf-8"))
    return h.hexdigest()[:24]


def _toolchain_signature(build_cmd: list[str]) -> str:
    if build_cmd and "cargo" in Path(build_cmd[0]).name:
        try:
            proc = subprocess.run(
                ["rustc", "--version"],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                check=False,
            )
            if proc.returncode == 0:
                return proc.stdout.strip()
        except OSError:
            pass
    return "generic"


def _cleanup_worktree(repo_root: Path, wt_path: Path) -> None:
    subprocess.run(
        ["git", "-C", str(repo_root), "worktree", "remove", "--force", str(wt_path)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if wt_path.exists():
        shutil.rmtree(wt_path, ignore_errors=True)
    subprocess.run(
        ["git", "-C", str(repo_root), "worktree", "prune"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


def _evaluate_commit(
    repo_root: Path,
    commit: str,
    *,
    pe_path: Path,
    build_cmd: list[str],
    bin_relpath: str,
    criteria: CriteriaSpec,
    cache_dir: Path | None,
    shared_target_dir: Path | None,
    custom_eval_template: str | None,
    packages: list[Path],
    max_steps: int | None,
    wall_seconds: int,
    trace_env: bool,
    build_timeout_s: int,
    skip_build_error: bool,
    toolchain_tag: str,
    evaluator_hook: Callable[[Path, Path, str], EvalObservation] | None = None,
) -> CommitEvaluation:
    meta = _git(repo_root, "log", "-1", "--format=%T%n%s", commit)
    lines = meta.stdout.splitlines()
    tree_oid = lines[0].strip() if lines else commit
    subject = lines[1].strip() if len(lines) > 1 else ""

    cache_hit = False
    build_ms = 0.0
    cached_bin: Path | None = None
    if cache_dir is not None:
        key = compute_build_cache_key(tree_oid, build_cmd, bin_relpath, toolchain_tag)
        entry_dir = cache_dir / key
        candidate_bin = entry_dir / Path(bin_relpath).name
        if candidate_bin.is_file() and os.access(candidate_bin, os.X_OK):
            cached_bin = candidate_bin
            cache_hit = True

    with tempfile.TemporaryDirectory(prefix="xenora-sentinel-wt-") as tmp_root:
        wt_path = Path(tmp_root) / "wt"
        needs_worktree = (not cache_hit) or (custom_eval_template is not None) or (evaluator_hook is not None)
        try:
            if needs_worktree:
                _git(repo_root, "worktree", "add", "--detach", str(wt_path), commit)

            if not cache_hit:
                build_env = dict(os.environ)
                if shared_target_dir is not None:
                    shared_target_dir.mkdir(parents=True, exist_ok=True)
                    build_env["CARGO_TARGET_DIR"] = str(shared_target_dir.resolve())
                t_b0 = time.perf_counter()
                try:
                    bproc = subprocess.run(
                        build_cmd,
                        cwd=str(wt_path),
                        env=build_env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        errors="replace",
                        timeout=build_timeout_s,
                        check=False,
                    )
                except (OSError, subprocess.TimeoutExpired) as exc:
                    build_ms = round((time.perf_counter() - t_b0) * 1e3, 2)
                    if skip_build_error:
                        return CommitEvaluation(
                            commit=commit,
                            tree_oid=tree_oid,
                            subject=subject,
                            verdict="skip",
                            cache_hit=False,
                            build_ms=build_ms,
                            eval_ms=0.0,
                            reasons=[f"build error skipped: {exc}"],
                        )
                    raise RuntimeError(f"build failed on {commit[:8]}: {exc}") from exc
                build_ms = round((time.perf_counter() - t_b0) * 1e3, 2)
                if shared_target_dir is not None and bin_relpath.startswith("target/"):
                    built_bin = shared_target_dir.resolve() / bin_relpath[len("target/") :]
                else:
                    built_bin = wt_path / bin_relpath
                if bproc.returncode != 0 or not built_bin.is_file():
                    err_tail = (bproc.stderr or bproc.stdout)[-400:].strip()
                    if skip_build_error:
                        return CommitEvaluation(
                            commit=commit,
                            tree_oid=tree_oid,
                            subject=subject,
                            verdict="skip",
                            cache_hit=False,
                            build_ms=build_ms,
                            eval_ms=0.0,
                            reasons=[f"build exited {bproc.returncode} (missing={not built_bin.is_file()}): {err_tail}"],
                        )
                    raise RuntimeError(f"build exited {bproc.returncode} on {commit[:8]}: {err_tail}")

                if cache_dir is not None:
                    key = compute_build_cache_key(tree_oid, build_cmd, bin_relpath, toolchain_tag)
                    entry_dir = cache_dir / key
                    entry_dir.mkdir(parents=True, exist_ok=True)
                    target_file = entry_dir / Path(bin_relpath).name
                    tmp_file = entry_dir / f".tmp-{os.getpid()}-{target_file.name}"
                    shutil.copy2(built_bin, tmp_file)
                    tmp_file.chmod(0o755)
                    tmp_file.replace(target_file)
                    (entry_dir / "meta.json").write_text(
                        json.dumps(
                            {
                                "commit": commit,
                                "tree_oid": tree_oid,
                                "bin_relpath": bin_relpath,
                                "build_cmd": build_cmd,
                                "toolchain": toolchain_tag,
                            },
                            indent=2,
                            sort_keys=True,
                        )
                        + "\n",
                        encoding="utf-8",
                    )
                    run_bin = target_file
                else:
                    run_bin = built_bin
            else:
                assert cached_bin is not None
                run_bin = cached_bin

            t_e0 = time.perf_counter()
            if evaluator_hook is not None:
                obs = evaluator_hook(run_bin, wt_path, commit)
            else:
                if custom_eval_template is not None:
                    eval_cmd = [
                        part.replace("{bin}", str(run_bin))
                        .replace("{worktree}", str(wt_path))
                        .replace("{pe}", str(pe_path))
                        for part in shlex.split(custom_eval_template)
                    ]
                else:
                    eval_cmd = [
                        str(run_bin),
                        "run",
                        "--pe",
                        str(pe_path),
                        "--experimental",
                        "--trace",
                        "--startup-report",
                        "--wall-seconds",
                        str(wall_seconds),
                    ]
                    if max_steps is not None:
                        eval_cmd.extend(["--max-steps", str(max_steps)])
                    for pkg in packages:
                        eval_cmd.extend(["--package", str(pkg)])

                run_env = dict(os.environ)
                run_env.setdefault("MTL_DEBUG_LAYER", "0")
                run_env.setdefault("MTL_SHADER_VALIDATION", "0")
                if trace_env:
                    run_env["XENORA_SERVICE_TRACE"] = "1"
                    run_env["XENORA_FAULT_TRACE"] = "1"
                    run_env["XENORA_EXCEPTION_TRACE"] = "1"

                try:
                    rproc = subprocess.run(
                        eval_cmd,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        errors="replace",
                        env=run_env,
                        timeout=wall_seconds + 20,
                        check=False,
                    )
                    combined = "\n".join(p for p in (rproc.stdout, rproc.stderr) if p)
                    obs = evaluate_criteria(combined, rproc.returncode, criteria)
                except (OSError, subprocess.TimeoutExpired) as exc:
                    obs = EvalObservation(
                        returncode=-1,
                        guest_instructions=None,
                        termination_reason=f"eval_error:{exc}",
                        outcome_kind="supervisor_error",
                        guest_status=None,
                        observed_stages=(),
                        passed=False,
                        reasons=(f"execution timed out or errored: {exc}",),
                    )
            eval_ms = round((time.perf_counter() - t_e0) * 1e3, 2)
        finally:
            if needs_worktree:
                _cleanup_worktree(repo_root, wt_path)

    return CommitEvaluation(
        commit=commit,
        tree_oid=tree_oid,
        subject=subject,
        verdict="good" if obs.passed else "bad",
        cache_hit=cache_hit,
        build_ms=build_ms,
        eval_ms=eval_ms,
        returncode=obs.returncode,
        guest_instructions=obs.guest_instructions,
        termination_reason=obs.termination_reason,
        outcome_kind=obs.outcome_kind,
        observed_stages=list(obs.observed_stages),
        reasons=list(obs.reasons),
    )


def resolve_commit_range(
    repo_root: Path,
    good_ref: str,
    bad_ref: str,
    *,
    first_parent: bool = False,
) -> list[str]:
    """Return ordered [good, ..., bad] commit SHAs without mutating repo_root."""
    good_sha = _git(repo_root, "rev-parse", f"{good_ref}^{{commit}}").stdout.strip()
    bad_sha = _git(repo_root, "rev-parse", f"{bad_ref}^{{commit}}").stdout.strip()
    if good_sha == bad_sha:
        raise ValueError("good and bad resolve to the same commit")
    anc = _git(repo_root, "merge-base", "--is-ancestor", good_sha, bad_sha, check=False)
    if anc.returncode != 0:
        raise ValueError(f"good commit {good_sha[:8]} is not an ancestor of bad commit {bad_sha[:8]}")
    args = ["rev-list", "--ancestry-path", "--reverse"]
    if first_parent:
        args.append("--first-parent")
    args.append(f"{good_sha}..{bad_sha}")
    tail = [line.strip() for line in _git(repo_root, *args).stdout.splitlines() if line.strip()]
    if not tail:
        raise ValueError(f"no commits found in range {good_sha[:8]}..{bad_sha[:8]}")
    return [good_sha, *tail]


def run_bisection(
    repo_root: Path,
    good_ref: str,
    bad_ref: str,
    *,
    pe_path: Path,
    build_cmd: list[str],
    bin_relpath: str,
    criteria: CriteriaSpec,
    cache_dir: Path | None = _DEFAULT_CACHE_DIR,
    shared_target_dir: Path | None = None,
    custom_eval_template: str | None = None,
    packages: list[Path] | None = None,
    max_steps: int | None = None,
    wall_seconds: int = 30,
    trace_env: bool = True,
    build_timeout_s: int = 300,
    first_parent: bool = False,
    skip_build_error: bool = True,
    verify_bounds: bool = True,
    evaluator_hook: Callable[[Path, Path, str], EvalObservation] | None = None,
) -> BisectionResult:
    """Binary-search [good_ref..bad_ref] using isolated worktrees and build cache."""
    repo_root = repo_root.resolve()
    pe_abs = pe_path.resolve()
    pkg_abs = [p.resolve() for p in (packages or [])]
    commits = resolve_commit_range(repo_root, good_ref, bad_ref, first_parent=first_parent)
    toolchain_tag = _toolchain_signature(build_cmd)

    evaluated: dict[int, CommitEvaluation] = {}
    eval_order: list[CommitEvaluation] = []

    def _run_idx(idx: int) -> CommitEvaluation:
        if idx in evaluated:
            return evaluated[idx]
        ev = _evaluate_commit(
            repo_root,
            commits[idx],
            pe_path=pe_abs,
            build_cmd=build_cmd,
            bin_relpath=bin_relpath,
            criteria=criteria,
            cache_dir=cache_dir,
            shared_target_dir=shared_target_dir,
            custom_eval_template=custom_eval_template,
            packages=pkg_abs,
            max_steps=max_steps,
            wall_seconds=wall_seconds,
            trace_env=trace_env,
            build_timeout_s=build_timeout_s,
            skip_build_error=skip_build_error,
            toolchain_tag=toolchain_tag,
            evaluator_hook=evaluator_hook,
        )
        evaluated[idx] = ev
        eval_order.append(ev)
        return ev

    good_idx = 0
    bad_idx = len(commits) - 1

    if verify_bounds:
        g_ev = _run_idx(good_idx)
        if g_ev.verdict != "good":
            raise RuntimeError(f"good commit {commits[0][:8]} failed criteria: {g_ev.reasons}")
        b_ev = _run_idx(bad_idx)
        if b_ev.verdict != "bad":
            raise RuntimeError(f"bad commit {commits[-1][:8]} unexpectedly passed criteria")

    while bad_idx - good_idx > 1:
        mid = (good_idx + bad_idx) // 2
        probe_idx: int | None = None
        max_offset = max(mid - good_idx, bad_idx - mid)
        for off in range(max_offset):
            for cand in (mid + off, mid - off):
                if good_idx < cand < bad_idx and cand not in evaluated:
                    probe_idx = cand
                    break
            if probe_idx is not None:
                break
        if probe_idx is None:
            break

        ev = _run_idx(probe_idx)
        if ev.verdict == "good":
            good_idx = probe_idx
        elif ev.verdict == "bad":
            bad_idx = probe_idx
        # if skip: stays in `evaluated[probe_idx]`, next loop picks nearest untested neighbor

    ambiguous = [
        commits[i]
        for i in range(good_idx + 1, bad_idx)
        if evaluated.get(i, None) is not None and evaluated[i].verdict == "skip"
    ]
    first_bad = commits[bad_idx] if bad_idx < len(commits) else None
    first_bad_subj = (
        evaluated[bad_idx].subject
        if bad_idx in evaluated
        else _git(repo_root, "log", "-1", "--format=%s", commits[bad_idx]).stdout.strip()
    )

    return BisectionResult(
        schema_version=1,
        repo_root=str(repo_root),
        good_commit=commits[0],
        bad_commit=commits[-1],
        first_bad_commit=first_bad,
        first_bad_subject=first_bad_subj,
        last_good_commit=commits[good_idx],
        ambiguous_commits=ambiguous,
        total_commits_in_range=len(commits),
        evaluated_commits=len(eval_order),
        cache_hits=sum(1 for e in eval_order if e.cache_hit),
        criteria=criteria.to_dict(),
        evaluations=eval_order,
    )


def format_bisection_markdown(res: BisectionResult) -> str:
    """Render bisection findings as a concise Markdown summary."""
    lines = [
        "# Xenora Regression Bisection Report",
        "",
        f"- **Range:** `{res.good_commit[:12]}..{res.bad_commit[:12]}` (`{res.total_commits_in_range}` commits)",
        f"- **First bad commit:** `{res.first_bad_commit[:12] if res.first_bad_commit else 'unknown'}` — {res.first_bad_subject or ''}",
        f"- **Last known good commit:** `{res.last_good_commit[:12] if res.last_good_commit else 'unknown'}`",
        f"- **Evaluated commits:** `{res.evaluated_commits}` (cache hits: `{res.cache_hits}`)",
        "",
    ]
    if res.ambiguous_commits:
        lines.extend(
            [
                "## Ambiguous Skipped Commits",
                "",
                *[f"- `{c[:12]}` (unbuildable / skipped)" for c in res.ambiguous_commits],
                "",
            ]
        )
    lines.extend(
        [
            "## Evaluation Trace",
            "",
            "| # | Commit | Verdict | Cache Hit | Build (ms) | Eval (ms) | Steps | Termination | Notes |",
            "| --- | --- | --- | --- | ---: | ---: | ---: | --- | --- |",
        ]
    )
    for idx, ev in enumerate(res.evaluations, 1):
        note = "; ".join(ev.reasons[:2]) if ev.reasons else "ok"
        lines.append(
            f"| {idx} | `{ev.commit[:10]}` | **{ev.verdict}** | `{ev.cache_hit}` | "
            f"{ev.build_ms:.1f} | {ev.eval_ms:.1f} | {ev.guest_instructions or 'n/a'} | "
            f"`{ev.termination_reason or 'n/a'}` | {note} |"
        )
    return "\n".join(lines) + "\n"


def _cmd_cache(args: argparse.Namespace) -> int:
    cache_dir: Path = args.cache_dir
    if args.command == "cache-list":
        if not cache_dir.exists():
            print("cache empty")
            return 0
        entries = sorted(p for p in cache_dir.iterdir() if p.is_dir())
        for entry in entries:
            meta_f = entry / "meta.json"
            meta = json.loads(meta_f.read_text(encoding="utf-8")) if meta_f.is_file() else {}
            print(f"{entry.name} commit={meta.get('commit', '?')[:10]} tree={meta.get('tree_oid', '?')[:10]} bin={meta.get('bin_relpath', '?')}")
        print(f"total cached builds: {len(entries)}")
        return 0
    if args.command == "cache-prune":
        if cache_dir.exists():
            shutil.rmtree(cache_dir)
        print(f"pruned cache: {cache_dir}")
        return 0
    return 2


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_bi = sub.add_parser("bisect", help="bisect a regression using isolated worktrees")
    p_bi.add_argument("--repo", type=Path, default=Path("."))
    p_bi.add_argument("--good", required=True)
    p_bi.add_argument("--bad", required=True)
    p_bi.add_argument("--pe", type=Path, required=True)
    p_bi.add_argument("--package", type=Path, action="append", default=[])
    p_bi.add_argument("--build-cmd", default="cargo build --locked --release -p xenora")
    p_bi.add_argument("--bin-relpath", default="target/release/xenora")
    p_bi.add_argument("--cache-dir", type=Path, default=_DEFAULT_CACHE_DIR)
    p_bi.add_argument("--no-cache", action="store_true")
    p_bi.add_argument("--shared-target-dir", type=Path, default=None)
    p_bi.add_argument("--custom-eval", default=None)
    p_bi.add_argument("--expect-exit-code", type=int, default=None)
    p_bi.add_argument("--expect-guest-status", type=int, default=None)
    p_bi.add_argument("--expect-outcome-kind", default=None)
    p_bi.add_argument("--expect-exit-reason", default=None)
    p_bi.add_argument("--min-steps", type=int, default=None)
    p_bi.add_argument("--max-steps", type=int, default=None)
    p_bi.add_argument("--require-stage", action="append", default=[])
    p_bi.add_argument("--require-pattern", action="append", default=[])
    p_bi.add_argument("--forbid-pattern", action="append", default=[])
    p_bi.add_argument("--max-guest-steps", type=int, default=None)
    p_bi.add_argument("--wall-seconds", type=int, default=30)
    p_bi.add_argument("--build-timeout", type=int, default=300)
    p_bi.add_argument("--no-trace-env", action="store_true")
    p_bi.add_argument("--first-parent", action="store_true")
    p_bi.add_argument("--fail-on-build-error", action="store_true")
    p_bi.add_argument("--json-out", type=Path, default=None)
    p_bi.add_argument("--md-out", type=Path, default=None)

    for cname in ("cache-list", "cache-prune"):
        pc = sub.add_parser(cname, help=f"{cname} compiled bisector artifacts")
        pc.add_argument("--cache-dir", type=Path, default=_DEFAULT_CACHE_DIR)

    args = parser.parse_args(argv)
    if args.command in {"cache-list", "cache-prune"}:
        return _cmd_cache(args)

    criteria = CriteriaSpec(
        expect_exit_code=args.expect_exit_code,
        expect_guest_status=args.expect_guest_status,
        expect_outcome_kind=args.expect_outcome_kind,
        expect_exit_reason=args.expect_exit_reason,
        min_steps=args.min_steps,
        max_steps=args.max_steps,
        require_stages=tuple(args.require_stage),
        require_patterns=tuple(args.require_pattern),
        forbid_patterns=tuple(args.forbid_pattern),
    )
    try:
        res = run_bisection(
            args.repo,
            args.good,
            args.bad,
            pe_path=args.pe,
            build_cmd=shlex.split(args.build_cmd),
            bin_relpath=args.bin_relpath,
            criteria=criteria,
            cache_dir=None if args.no_cache else args.cache_dir,
            shared_target_dir=args.shared_target_dir,
            custom_eval_template=args.custom_eval,
            packages=args.package,
            max_steps=args.max_guest_steps,
            wall_seconds=args.wall_seconds,
            trace_env=not args.no_trace_env,
            build_timeout_s=args.build_timeout,
            first_parent=args.first_parent,
            skip_build_error=not args.fail_on_build_error,
        )
    except (ValueError, RuntimeError, subprocess.CalledProcessError) as exc:
        print(f"bisector: {exc}", file=sys.stderr)
        return 2

    md = format_bisection_markdown(res)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(res.to_dict(), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")
    if not args.json_out and not args.md_out:
        sys.stdout.write(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
