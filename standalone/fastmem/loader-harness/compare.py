"""Alternate opt-in and default loader measurements using a single patched binary."""
import os
import platform
import re
import statistics
import subprocess
import sys
from pathlib import Path

if platform.system() != "Darwin" or platform.machine() != "arm64":
    sys.exit("Requires native Apple Silicon")
binary = Path(sys.argv[1]).resolve(strict=True)
if subprocess.check_output(["lipo", "-archs", binary], text=True).strip() != "arm64":
    sys.exit("Expected a thin ARM64 harness")
samples = {}
for round_index in range(4):
    for flag in ("01" if round_index % 2 == 0 else "10"):
        output = subprocess.check_output(
            [binary, "--loader-only"], text=True, env=dict(os.environ, XENORA_FASTMEM=flag)
        )
        print(output, end="", flush=True)
        rows = re.findall(r"^(64|4096) (read|write) loader median ([\d.]+) ns", output, re.M)
        if len(rows) != 4:
            sys.exit("Incomplete benchmark output")
        for count, operation, median in rows:
            samples.setdefault((count, operation, flag), []).append(float(median))
for key, values in sorted(samples.items()):
    print(*key, "median of medians (ns)", round(statistics.median(values), 3))
