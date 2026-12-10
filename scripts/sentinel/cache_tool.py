#!/usr/bin/env python3
"""SKYFALL V74.1 Xenora cache inventory and guarded cleanup.

Reports sizes for verified Xenora-owned cache locations only:

- `$XDG_CACHE_HOME/xenora` or `~/.cache/xenora`
- `~/Library/Caches/Xenora` (macOS)

The Cargo `target/` directory is reported for information but is a build
artifact directory, never a cleanup target. Cleanup requires the exact
confirmation string on the command line, defaults to dry-run, refuses to
follow symlinked roots, and never touches saves or unrelated files.
"""
import argparse
import json
import os
import shutil
import sys
from pathlib import Path

SCHEMA_VERSION = 1
CONFIRM = "DELETE XENORA CACHE"


def cache_roots(home):
    roots = []
    xdg = os.environ.get("XDG_CACHE_HOME")
    roots.append(Path(xdg) / "xenora" if xdg else home / ".cache" / "xenora")
    roots.append(home / "Library" / "Caches" / "Xenora")
    return roots


DEFAULT_MAX_AGE_DAYS = 90


def dir_size(path):
    total = 0
    files = 0
    oldest = None
    newest = None
    for root, dirs, names in os.walk(path):
        dirs[:] = [d for d in dirs if not Path(root, d).is_symlink()]
        for name in names:
            candidate = Path(root, name)
            if candidate.is_symlink():
                continue
            try:
                stat = candidate.stat()
                total += stat.st_size
                files += 1
                oldest = stat.st_mtime if oldest is None else min(oldest, stat.st_mtime)
                newest = stat.st_mtime if newest is None else max(newest, stat.st_mtime)
            except OSError:
                continue
    return total, files, oldest, newest


def inventory(home=None, repo=None, max_age_days=DEFAULT_MAX_AGE_DAYS, now=None):
    import time

    now = time.time() if now is None else now
    home = home or Path.home()
    entries = []
    for root in cache_roots(home):
        exists = root.exists() and not root.is_symlink()
        size, files, oldest, newest = dir_size(root) if exists else (0, 0, None, None)
        stale = bool(
            oldest is not None and (now - oldest) > max_age_days * 86_400
        )
        entries.append({
            "path_kind": "xenora-cache",
            "exists": exists,
            "symlinked": root.is_symlink(),
            "bytes": size,
            "files": files,
            "oldest_mtime": int(oldest) if oldest is not None else None,
            "newest_mtime": int(newest) if newest is not None else None,
            "stale_candidate": stale,
            "cleanup_eligible": bool(exists and not root.is_symlink()),
        })
    target = (repo or Path.cwd()) / "target"
    if target.is_dir():
        size, files, oldest, newest = dir_size(target)
        entries.append({
            "path_kind": "cargo-target (build artifacts, never cleaned)",
            "exists": True,
            "bytes": size,
            "files": files,
            "oldest_mtime": int(oldest) if oldest is not None else None,
            "newest_mtime": int(newest) if newest is not None else None,
            "stale_candidate": False,
            "cleanup_eligible": False,
        })
    return {
        "schema_version": SCHEMA_VERSION,
        "max_age_days": max_age_days,
        "entries": entries,
    }


def cleanup(home=None, confirm=""):
    if confirm != CONFIRM:
        return {"schema_version": SCHEMA_VERSION, "cleaned": False,
                "reason": f"confirmation string {CONFIRM!r} required; dry run only"}
    home = home or Path.home()
    removed = []
    for root in cache_roots(home):
        if root.is_symlink() or not root.exists():
            continue
        size, files, _, _ = dir_size(root)
        shutil.rmtree(root)
        removed.append({"bytes": size, "files": files})
    return {"schema_version": SCHEMA_VERSION, "cleaned": True, "removed": removed}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS,
                        help="entries whose oldest file exceeds this age are stale candidates")
    parser.add_argument("--clean", action="store_true", help="delete eligible Xenora caches (dry-run unless --confirm)")
    parser.add_argument("--confirm", default="", help=f"exact confirmation string: {CONFIRM}")
    parser.add_argument("--output", type=Path, help="write JSON report here instead of stdout")
    args = parser.parse_args(argv)
    report = inventory(repo=args.repo, max_age_days=args.max_age_days)
    if args.clean:
        report["cleanup"] = cleanup(confirm=args.confirm)
    text = json.dumps(report, indent=1, sort_keys=True) + "\n"
    if args.output:
        args.output.write_text(text, encoding="utf-8")
        print("cache inventory written")
    else:
        print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
