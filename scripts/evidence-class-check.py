#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the evidence discipline of docs/claims.toml.

For every claim entry this checks that:

* the ID is a unique CLAIM-* identifier;
* ``class`` is one of the declared evidence classes A, B, D, E or U;
* a non-empty verification field is present (``verification``, or the
  existing ``test`` field, or ``evidence``);
* every test or script path named by the verification field exists, and a
  ``cargo test -p PKG --test NAME`` target resolves to
  ``crates/PKG/tests/NAME.rs``.

Usage:
    scripts/evidence-class-check.py [--json] [--claims PATH] [--root PATH]

Exit status: 0 when no violation is found, 1 on violations, 2 on a usage or
parse error. Requires Python 3.11+ for the standard-library ``tomllib``.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - depends on the interpreter
    tomllib = None

CLASSES = ("A", "B", "D", "E", "U")
CLASS_SET = set(CLASSES)
VERIFICATION_FIELDS = ("verification", "test", "evidence")
CLAIM_ID = re.compile(r"^CLAIM-[A-Z0-9]+(?:-[A-Z0-9]+)*$")

PATH_EXTENSIONS = {
    ".c", ".cpp", ".h", ".json", ".m", ".md", ".metal", ".msl", ".py",
    ".rs", ".sh", ".toml", ".txt",
}
PATH_PREFIXES = (
    "crates/", "docs/", "fixtures/", "scripts/", "shaders/", "src/",
    "tests/", "tools/",
)
PATH_TOKEN = re.compile(r"[A-Za-z0-9_.@+-]+(?:/[A-Za-z0-9_.@+-]+)+")
URL = re.compile(r"https?://\S+")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Check evidence classes and verification paths in claims.toml."
    )
    parser.add_argument("--json", action="store_true", help="emit machine-readable JSON")
    parser.add_argument(
        "--claims",
        metavar="PATH",
        help="claim registry (default: docs/claims.toml under --root)",
    )
    parser.add_argument(
        "--root",
        metavar="PATH",
        help="repository root used to resolve referenced paths (default: script parent)",
    )
    return parser.parse_args()


def referenced_paths(text: str) -> list[str]:
    """Return the test/script paths named in a verification string."""
    without_urls = URL.sub(" ", text)
    found = set()
    for match in PATH_TOKEN.finditer(without_urls):
        token = match.group(0).strip("./")
        token = token.split("#", 1)[0].rstrip(".,;:)]}")
        if not token or token.startswith("http"):
            continue
        suffix = Path(token).suffix.lower()
        if suffix in PATH_EXTENSIONS or token.startswith(PATH_PREFIXES):
            found.add(token)
    return sorted(found)


def cargo_test_targets(text: str) -> list[str]:
    """Return crate-relative integration test paths implied by cargo commands."""
    tests = re.findall(r"--test\s+([A-Za-z0-9_:-]+)", text)
    if not tests:
        return []
    packages = re.findall(r"(?:-p|--package)\s+([A-Za-z0-9_-]+)", text)
    manifests = re.findall(r"--manifest-path\s+([^\s]+)", text)
    targets = []
    for test in tests:
        test = test.split("::", 1)[0]
        if packages:
            for package in packages:
                short = package[len("xenora-"):] if package.startswith("xenora-") else package
                targets.append(f"crates/{short}/tests/{test}.rs")
        elif manifests:
            manifest = manifests[0].rstrip(".,;:)")
            parent = str(Path(manifest).parent).replace("\\", "/")
            parent = "" if parent == "." else parent + "/"
            targets.append(f"{parent}tests/{test}.rs")
    return sorted(set(targets))


def check_claim(entry: dict, root: Path, seen: dict[str, int]) -> dict:
    violations: list[str] = []
    identifier = entry.get("id")
    if not isinstance(identifier, str) or not CLAIM_ID.fullmatch(identifier):
        violations.append(f"invalid claim ID {identifier!r}")
        identifier = str(identifier or "<missing>")
    elif identifier in seen:
        violations.append(f"duplicate claim ID {identifier}")
    seen[identifier] = seen.get(identifier, 0) + 1

    evidence = entry.get("class")
    if evidence not in CLASS_SET:
        violations.append(
            f"invalid evidence class {evidence!r}; expected one of {', '.join(CLASSES)}"
        )

    field = next(
        (name for name in VERIFICATION_FIELDS if str(entry.get(name, "")).strip()),
        None,
    )
    verification = str(entry.get(field, "")) if field else ""
    if field is None:
        violations.append(
            "missing verification field (verification, test or evidence)"
        )

    paths = []
    for path in referenced_paths(verification):
        exists = (root / path).exists()
        paths.append({"path": path, "exists": exists, "source": "text"})
        if not exists:
            violations.append(f"referenced path does not exist: {path}")

    for path in cargo_test_targets(verification):
        exists = (root / path).exists()
        paths.append({"path": path, "exists": exists, "source": "cargo-test"})
        if not exists:
            violations.append(f"cargo test target does not exist: {path}")

    return {
        "id": identifier,
        "class": evidence if evidence in CLASS_SET else None,
        "verification_field": field,
        "verification": verification,
        "paths": paths,
        "violations": violations,
    }


def print_table(results: list[dict]) -> None:
    id_width = max([len("ID")] + [len(result["id"]) for result in results])
    class_width = max([len("CLASS")] + [
        len(result["class"]) for result in results if result["class"]
    ])
    field_width = max([len("VERIF")] + [
        len(result["verification_field"] or "-") for result in results
    ])
    header = (
        f"{'ID':<{id_width}}  {'CLASS':<{class_width}}  "
        f"{'VERIF':<{field_width}}  {'STATUS':<6}  DETAIL"
    )
    print(header)
    print("-" * len(header))
    for result in results:
        status = "ok" if not result["violations"] else "FAIL"
        if result["violations"]:
            detail = "; ".join(result["violations"])
        elif result["paths"]:
            detail = ", ".join(
                f"{item['path']} ({'ok' if item['exists'] else 'missing'})"
                for item in result["paths"]
            )
        else:
            detail = "no path reference"
        print(
            f"{result['id']:<{id_width}}  "
            f"{(result['class'] or '?'):<{class_width}}  "
            f"{(result['verification_field'] or '-'):<{field_width}}  "
            f"{status:<6}  {detail}"
        )


def main() -> int:
    args = parse_args()
    script_root = Path(__file__).resolve().parent.parent
    root = Path(args.root).resolve() if args.root else script_root
    claims_path = Path(args.claims) if args.claims else root / "docs" / "claims.toml"

    if tomllib is None:
        print(
            "error: tomllib is unavailable; run this check with Python 3.11 or newer",
            file=sys.stderr,
        )
        return 2
    if not claims_path.is_file():
        print(f"error: claim registry not found: {claims_path}", file=sys.stderr)
        return 2
    try:
        registry = tomllib.loads(claims_path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        print(f"error: cannot read {claims_path}: {error}", file=sys.stderr)
        return 2

    claims = registry.get("claim", [])
    if not isinstance(claims, list):
        print("error: 'claim' is not an array of tables", file=sys.stderr)
        return 2

    seen: dict[str, int] = {}
    results = [check_claim(entry, root, seen) for entry in claims]
    violations = sum(len(result["violations"]) for result in results)
    counts = Counter(result["class"] for result in results if result["class"])

    payload = {
        "ok": violations == 0,
        "claims_file": str(claims_path),
        "root": str(root),
        "summary": {
            "claims": len(results),
            "violations": violations,
            "by_class": {name: counts.get(name, 0) for name in CLASSES},
        },
        "claims": results,
    }

    if args.json:
        print(json.dumps(payload, indent=2, sort_keys=False))
    else:
        print_table(results)
        counts_text = ", ".join(f"{name}={counts.get(name, 0)}" for name in CLASSES)
        print()
        print(
            f"Checked {len(results)} claims ({counts_text}); "
            f"{violations} violation(s)."
        )
        if violations:
            print("RESULT: FAIL")
        else:
            print("RESULT: PASS")

    return 0 if violations == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
