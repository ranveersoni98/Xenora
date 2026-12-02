#!/usr/bin/env python3
"""Compare live registry inventory with historical, committed inventories.

Missing resolution keys must have a nonempty explanation keyed by
"library!kind!symbol" in a JSON object. No explanation is implied by status.
Run runtime_inventory.py --check first so the current report reflects the live
standard registry. Historical inventories are snapshots, not proof of handler
semantics or of the configuration used by a previous guest run.
"""
import argparse
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
HISTORY = [
    "7ab3f9f3f8e3c23f903a4832076255d7babe33bc",
    "9fb27fab30cbb6bc01d0acae156a4a397c138c45",
]


def keys(report):
    return {
        (entry["library"].lower(), entry["kind"], entry["symbol"])
        for group in ("services", "aliases")
        for entry in report[group]
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", action="append", help="historical commit; may be repeated")
    parser.add_argument("--explanations", type=Path, help="JSON object of explained missing keys")
    args = parser.parse_args()
    subprocess.run([sys.executable, "scripts/audit/runtime_inventory.py", "--check"], cwd=ROOT, check=True)
    current = keys(json.loads((ROOT / "docs/runtime/inventory.json").read_text()))
    explanations = json.loads(args.explanations.read_text()) if args.explanations else {}
    if not isinstance(explanations, dict) or any(not isinstance(v, str) or not v.strip() for v in explanations.values()):
        parser.error("explanations must be an object with nonempty string values")
    missing = {}
    for ref in args.reference or HISTORY:
        raw = subprocess.check_output(["git", "show", f"{ref}:docs/runtime/inventory.json"], cwd=ROOT)
        for key in keys(json.loads(raw)) - current:
            missing.setdefault("!".join(key), []).append(ref)
    unresolved = {key: refs for key, refs in missing.items() if key not in explanations}
    for key, refs in sorted(unresolved.items()):
        print(f"{key}: missing from current registry (historical: {', '.join(refs)})")
    unused = sorted(set(explanations) - set(missing))
    for key in unused:
        print(f"{key}: explanation does not match a missing key")
    print(f"{len(missing)} missing keys; {len(unresolved)} unexplained; {len(unused)} stale explanations")
    return bool(unresolved or unused)


if __name__ == "__main__":
    sys.exit(main())
