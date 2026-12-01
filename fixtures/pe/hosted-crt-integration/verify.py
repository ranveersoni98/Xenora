# SPDX-License-Identifier: GPL-3.0-or-later
"""Build and replay the original R1 hosted C guest on Apple Silicon.

Pass the native Xenora CLI and a directory for the generated evidence.
The guest requires the six UCRT collation, rounding and aligned heap
exports together. A failure before guest entry fails the verifier.
"""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runner", type=Path, help="native Xenora executable")
    parser.add_argument(
        "output_directory", type=Path, help="parent directory for fresh evidence"
    )
    options = parser.parse_args()
    fixture = Path(__file__).resolve().parent
    repository = fixture.parents[2]
    runner = options.runner.resolve()
    output_root = options.output_directory.resolve()
    output_root.mkdir(parents=True, exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="hosted-crt-integration-", dir=output_root))
    print(f"Evidence in {output}", flush=True)

    with (output / "native-build.log").open("wb") as log:
        subprocess.run(
            ["sh", repository / "scripts/check-native-tool.sh", runner],
            stdout=log,
            stderr=subprocess.STDOUT,
            check=True,
        )
        subprocess.run(
            ["sh", fixture / "build.sh", output / "pe"],
            stdout=log,
            stderr=subprocess.STDOUT,
            check=True,
        )

    cases = [
        ("valid", "valid", 0),
        ("malformed", "malformed", 22),
        ("fresh", "valid", 0),
        ("reordered", "reordered", 0),
    ]
    all_passed = True
    for optimization in ("O1", "O2"):
        image = output / "pe" / f"r1-hosted-crt-{optimization}.exe"
        digest = hashlib.sha256(image.read_bytes()).hexdigest()
        for name, input_name, expected_status in cases:
            label = f"{optimization}-{name}"
            invocation = [
                "arch", "-arm64", runner, "run", "--experimental",
                "--startup-report", "--wall-seconds", "10", "--sha256", digest,
                "--pe", image,
            ]
            report_path = output / f"{label}.report"
            expected = b""
            if expected_status == 0:
                expected = (fixture / f"{input_name}.expected").read_bytes()
                expected = expected.replace(b"\r\n", b"\n")
                invocation.extend(
                    ["--export-guest-file", "r1-sorted-report.txt", report_path]
                )

            run = subprocess.run(
                invocation,
                input=(fixture / f"{input_name}.txt").read_bytes(),
                capture_output=True,
                timeout=20,
            )
            (output / f"{label}.stdout").write_bytes(run.stdout)
            (output / f"{label}.stderr").write_bytes(run.stderr)
            reports = [
                json.loads(line.removeprefix(b"xenora-startup "))
                for line in run.stderr.splitlines()
                if line.startswith(b"xenora-startup ")
            ]
            report = reports[0] if len(reports) == 1 else {}
            outcome = report.get("outcome", {})
            stage = report.get("last_completed_stage")
            matches = (
                report.get("protocol") == "complete"
                and stage == "entry_returned"
                and outcome.get("kind") == "guest_exit"
                and outcome.get("guest_status") == expected_status
                and run.returncode == expected_status
                and run.stdout == expected.replace(b"\n", b"\r\n")
                and (
                    expected_status != 0
                    or (report_path.is_file() and report_path.read_bytes() == expected)
                )
            )
            all_passed &= matches
            print(f"{label} exit={run.returncode} stage={stage} matched={matches}")
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
