#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
import json
import math
import struct
import sys
from decimal import Decimal, getcontext

# Preserve the reference corpus precision through subtraction and scaling.
getcontext().prec = 200


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: measure_ulp.py EXPECTED_TXT ACTUAL_BIN")
    with open(sys.argv[1]) as f:
        expected = [Decimal(line) for line in f if line.strip()]
    if not expected:
        raise SystemExit("empty corpus")
    with open(sys.argv[2], "rb") as f:
        data = f.read()
    if len(data) % 4 != 0:
        raise SystemExit("actual length not multiple of 4")
    actual = list(struct.unpack("<" + "f" * (len(data) // 4), data))
    if len(expected) != len(actual):
        raise SystemExit("mismatched lengths")
    count = len(expected)
    max_ulp = Decimal(0)
    worst_index = 0
    fractional_ulp = 0
    over_one_ulp = 0
    for i, (x, a) in enumerate(zip(expected, actual)):
        if not x.is_finite():
            raise SystemExit(f"invalid expected at {i}")
        ax = abs(x)
        if ax < Decimal(2) ** -126 or ax >= Decimal(2) ** 128:
            raise SystemExit(f"invalid magnitude at {i}")
        if not math.isfinite(a):
            raise SystemExit(f"invalid actual at {i}")
        # Convert only to find a tentative binade. Correct either side of an
        # exact power-of-two boundary using the decimal reference itself.
        e = math.frexp(float(ax))[1] - 1
        p = Decimal(2) ** e
        if ax >= p * 2:
            e += 1
        elif ax < p:
            e -= 1
        err = abs(Decimal.from_float(a) - x) / (Decimal(2) ** (e - 23))
        if err > max_ulp:
            max_ulp = err
            worst_index = i
        if 0 < err <= 1:
            fractional_ulp += 1
        elif err > 1:
            over_one_ulp += 1
    print(json.dumps({
        "count": count, "max_ulp": float(max_ulp),
        "worst_index": worst_index, "fractional_ulp": fractional_ulp,
        "over_one_ulp": over_one_ulp,
    }))


if __name__ == "__main__":
    main()
