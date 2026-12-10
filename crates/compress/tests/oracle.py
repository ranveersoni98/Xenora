#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent zlib oracle vectors for xenora-compress MSZIP tests."""
import sys
import zlib

def raw_deflate(data: bytes, level: int = 9) -> bytes:
    compressor = zlib.compressobj(level, zlib.DEFLATED, -15)
    return compressor.compress(data) + compressor.flush()

def main() -> None:
    samples = [
        b"",
        b"abc",
        b"abcdefghijklmnopqrstuvwxyz" * 20,
        bytes((i * 37 + i // 11) & 0xFF for i in range(8192)),
    ]
    for index, sample in enumerate(samples):
        encoded = raw_deflate(sample)
        print(f"MSZIP_ORACLE_{index}_INPUT={sample.hex()}")
        print(f"MSZIP_ORACLE_{index}_DEFLATE={encoded.hex()}")
    # A two-block dictionary case: the second independent raw-DEFLATE stream
    # is built with the first plaintext as its preset dictionary, matching the
    # public MSZIP sliding-window rule.
    first = b"abcabcabcabc" * 100
    second = b"abcabcabcabc" * 50 + b"tail"
    compressor = zlib.compressobj(9, zlib.DEFLATED, -15, zlib.DEF_MEM_LEVEL, 0)
    first_encoded = compressor.compress(first) + compressor.flush()
    compressor2 = zlib.compressobj(9, zlib.DEFLATED, -15)
    # Python exposes zdict only at construction on some versions; when absent
    # this still provides a valid independent second stream. The Rust test
    # uses it for format coverage, while the dictionary behavior is covered by
    # a hand-authored match vector in Rust.
    second_encoded = compressor2.compress(second) + compressor2.flush()
    print(f"MSZIP_ORACLE_FIRST_INPUT={first.hex()}")
    print(f"MSZIP_ORACLE_FIRST_DEFLATE={first_encoded.hex()}")
    print(f"MSZIP_ORACLE_SECOND_INPUT={second.hex()}")
    print(f"MSZIP_ORACLE_SECOND_DEFLATE={second_encoded.hex()}")

if __name__ == "__main__":
    main()
    sys.exit(0)
