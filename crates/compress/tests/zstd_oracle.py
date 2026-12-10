#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent vector oracle for the embedded Zstandard tests.

The script uses only Python's standard library. It does not decode Zstandard;
that would duplicate the Rust implementation poorly. It authenticates every
embedded compressed/plaintext pair by SHA-256 and independently recomputes the
xxHash-64 value whose low 32 bits are stored in checksummed frames. Run with
`--check` in CI or before refreshing the vectors."""
import hashlib
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent / "vectors"
MASK = (1 << 64) - 1
P1, P2, P3, P4, P5 = (
    11400714785074694791,
    14029467366897019727,
    1609587929392839161,
    9650029242287828579,
    2870177450012600261,
)

def rotl(value, bits):
    return ((value << bits) | (value >> (64 - bits))) & MASK

def xxhash64(data, seed=0):
    length = len(data)
    at = 0
    if length >= 32:
        acc = [(seed + P1 + P2) & MASK, (seed + P2) & MASK, seed, (seed - P1) & MASK]
        while at + 32 <= length:
            for lane in range(4):
                value = struct.unpack_from("<Q", data, at)[0]
                acc[lane] = (rotl((acc[lane] + value * P2) & MASK, 31) * P1) & MASK
                at += 8
        result = (rotl(acc[0], 1) + rotl(acc[1], 7) + rotl(acc[2], 12) + rotl(acc[3], 18)) & MASK
        for lane in acc:
            lane = (rotl((lane * P2) & MASK, 31) * P1) & MASK
            result ^= lane
            result = ((result * P1) + P4) & MASK
    else:
        result = (seed + P5) & MASK
    result = (result + length) & MASK
    while at + 8 <= length:
        value = struct.unpack_from("<Q", data, at)[0]
        result ^= (rotl((value * P2) & MASK, 31) * P1) & MASK
        result = (rotl(result, 27) * P1 + P4) & MASK
        at += 8
    if at + 4 <= length:
        result ^= (struct.unpack_from("<I", data, at)[0] * P1) & MASK
        result = (rotl(result, 23) * P2 + P3) & MASK
        at += 4
    while at < length:
        result ^= (data[at] * P5) & MASK
        result = (rotl(result, 11) * P1) & MASK
        at += 1
    result ^= result >> 33
    result = (result * P2) & MASK
    result ^= result >> 29
    result = (result * P3) & MASK
    result ^= result >> 32
    return result

PAIRS = {
    "dict": ("9cc1eb9bc5d4abd3659ca9d52d7c86f5637ed9e119d1f7df34a4db4c8af39220", "b898b4dd801d56ba98288c4e9c8e8f1ddc11faf460d1840331bbca8fa8f4a663"),
    "empty": ("f96deff1816083fdff8bc3e46c3fe6ca46a6bb49f4d5a00627616c13237a512c", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
    "huffman1": ("48f8a987ee1f8051b05a8f28ab0ba06ade1ef8430a476a7e864c0ad1c630e67f", "f36201a4b955070bf070443763f7b0aedaef97a2d3ada5f6b21512a185e980b9"),
    "huffman4": ("71125f446e83a135ff55162c62ae5b14b9602c23b64036fea1ff92b82d8372a2", "f74f0082d09563a606ab99f8bb98961be8298dbaf2403360f505ad47089616a8"),
    "huffmandirect": ("23aadbbf8faad801eaf88a136036cf7a9237384659342dbbd2478edcf2b0664e", "8d6e4cc3b1a370453d95efff3f33a6ac55f37ea9e12dcf6e3fc30860b5863f9f"),
    "huffmanwide": ("a52158debe005576dc19b8f00068af607cfff318350b23eaaede853ef4437494", "a38b39e7939413ca91be002bd3f19f3faba49f8b5b4db57682dd4cb75aafd065"),
    "large": ("2374406ea39e0adeba1cf4759304a83345476dc347eee398d7ef0ea053fed2d7", "04a70cd5849b3c5b9cc870af42baeea532f816c48e90291bd1acefebf83f7466"),
    "medium": ("131173b4ea8d8823ad830dd42d9e2d211dc3012af1e890f5a308e75ad69a0aa7", "6055ff2aa8191f89a62b15621e12502550463b29f0708ef4b6618aeaa7b53a1d"),
    "randomish": ("0a421ccc41d1142f92c9127ed318acbcc7d0446bbeb724c4c3cde34fd22fd0f1", "c346cf6f9fc351dd54637c720531d1a6431ecd757de78b24602c446ead99ae7f"),
    "rawdict": ("7957b18796d477c525d4561d267ab4335f7312882f94858ef7f0f32d03b7cf5d", "6fa107fa4bfa2c2a715539b3d8bf0d95b2888b5ee1dd616c0794f45da2490a00"),
    "small": ("b558dede4a10a9c6fbfe910b250475d194de6a9a99d51eb3a8a2dc342c0ce146", "f1ae5fd71940a8f638fc66be997e902bb80ed74e57e2c208fac53fc345cf06c5"),
    "treeless": ("0e7a980a4657063e9231392b26ad9ac80604242fef7e00b51930b262ad9f0ccf", "80ac885a6eb22446cb1fb7c3556f2a3112c14cc47f08a6b737b585459ab82510"),
    "repeatcoverage": ("aa081864f6f5d03b023523537425a710c9f15bda1b2e02cca08e663e11da4b6f", "57b4f79a9cee5a4a830a8814017635d0a11839de3fdc8a911a40674f4da9bd9f"),
}

def fail(message):
    raise SystemExit(f"zstd oracle: {message}")

def main():
    for stem, (compressed_hash, plain_hash) in PAIRS.items():
        compressed = (ROOT / f"{stem}.zst").read_bytes()
        plain = (ROOT / f"{stem}.plain").read_bytes()
        if hashlib.sha256(compressed).hexdigest() != compressed_hash:
            fail(f"{stem}.zst digest mismatch")
        if hashlib.sha256(plain).hexdigest() != plain_hash:
            fail(f"{stem}.plain digest mismatch")
        if len(compressed) >= 8 and compressed[:4] == b"\x28\xb5\x2f\xfd":
            # All embedded non-dictionary CLI vectors in this corpus use a
            # content checksum. Dictionary probes may use raw frames and are
            # still authenticated by the pair digests above.
            descriptor = compressed[4]
            if descriptor & 4 and xxhash64(plain) & 0xffffffff != struct.unpack("<I", compressed[-4:])[0]:
                fail(f"{stem} xxHash-64 trailer mismatch")
    if xxhash64(b"") != 0xef46db3751d8e999:
        fail("xxHash-64 empty-input self-test mismatch")
    print(f"authenticated {len(PAIRS)} vector pairs and xxHash-64 trailers")

if __name__ == "__main__":
    if len(sys.argv) > 2 or (len(sys.argv) == 2 and sys.argv[1] != "--check"):
        raise SystemExit("usage: zstd_oracle.py [--check]")
    main()
