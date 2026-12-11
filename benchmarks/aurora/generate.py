#!/usr/bin/env python3
"""Generate deterministic original payloads for LZ4 timing fixtures."""
from pathlib import Path
import random
import sys

out = Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)
random_source = random.Random(0xA0A0)
noise = random_source.randbytes(4 * 1024 * 1024)
(out / "noise.raw").write_bytes(noise)
pattern = bytes(index % 251 for index in range(65536))
mixed = b"".join(
    noise[offset : offset + 65536] if (offset // 65536) % 2 else pattern
    for offset in range(0, len(noise), 65536)
)
(out / "mixed.raw").write_bytes(mixed)
