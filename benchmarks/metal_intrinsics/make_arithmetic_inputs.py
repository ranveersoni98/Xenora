#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
import argparse
import os
import random
import struct
import sys

from decimal import Decimal, localcontext

random.seed(660)

# Exact binary32 results near the normal boundary can need more than 80
# significant decimal digits (2^-126 needs 89). Retain them exactly.
REFERENCE_PRECISION = 160


def generate_random_float32_in_range(low, high):
    """Generate a signed normal binary32 with a biased exponent in [low, high]."""
    sign_bit = random.randint(0, 1) << 31
    exponent_and_mantissa = random.randint(low, high) << 23
    remaining_mantissa = random.randint(0, (1 << 23) - 1)
    combined = sign_bit | exponent_and_mantissa | remaining_mantissa
    return struct.unpack('<f', struct.pack('<I', combined))[0]


def write_division_inputs(count, input_bin_path, expected_txt_path):
    """Generate division arithmetic inputs and decimal-expected output."""
    anchors = [(1.0, 1.0), (-1.0, 1.0), (1.5, 0.5)]
    with open(input_bin_path, 'wb') as bin_file, open(expected_txt_path, 'w') as txt_file:
        for i in range(count):
            if i < 3:
                a, b = anchors[i]
            else:
                a = generate_random_float32_in_range(115, 139)
                b = generate_random_float32_in_range(115, 139)
            bin_file.write(struct.pack('<ff', a, b))
            with localcontext() as ctx:
                ctx.prec = REFERENCE_PRECISION
                result = Decimal.from_float(a) / Decimal.from_float(b)
                txt_file.write(f"{result}\n")


def write_power_inputs(count, input_bin_path, expected_txt_path):
    """Generate power arithmetic inputs and decimal-expected output."""
    anchors = [(1.0, 0.0), (2.0, 2.0), (0.5, -2.0)]
    with open(input_bin_path, 'wb') as bin_file, open(expected_txt_path, 'w') as txt_file:
        for i in range(count):
            if i < 3:
                base, exp = anchors[i]
            else:
                base = struct.unpack(
                    '<f',
                    struct.pack('<f', random.uniform(0.25, 4.0))
                )[0]
                exp = struct.unpack(
                    '<f',
                    struct.pack('<f', random.uniform(-4, 4))
                )[0]
            a, b = base, exp
            bin_file.write(struct.pack('<ff', a, b))
            with localcontext() as ctx:
                ctx.prec = REFERENCE_PRECISION
                result = Decimal.from_float(a) ** Decimal.from_float(b)
                txt_file.write(f"{result}\n")


def write_reciprocal_inputs(count, input_bin_path, expected_txt_path):
    """Generate reciprocal arithmetic inputs and decimal-expected output.

    Numerator is always 1.0; denominator is a signed normal binary32 value
    whose exact reciprocal is normal. This includes all normal exponents
    -126 through 125 and exponent 126 with fraction zero only. Anchors cover
    both signs at the exponent/fraction extremes; remaining entries are
    RNG-generated.
    """
    # Deterministic anchors: both signs at exponent -126 (frac 0, 0x7fffff),
    # exponent 125 (frac 0, 0x7fffff), and exponent 126 (frac 0 only).
    anchor_specs = [
        (0, -126, 0),        # +, exp=-126, frac=0
        (0, -126, 0x7FFFFF), # +, exp=-126, frac=all_1s
        (0, 125, 0),         # +, exp=125, frac=0
        (0, 125, 0x7FFFFF),  # +, exp=125, frac=all_1s
        (0, 126, 0),         # +, exp=126, frac=0
        (1, -126, 0),        # -, exp=-126, frac=0
        (1, -126, 0x7FFFFF), # -, exp=-126, frac=all_1s
        (1, 125, 0),         # -, exp=125, frac=0
        (1, 125, 0x7FFFFF),  # -, exp=125, frac=all_1s
        (1, 126, 0),         # -, exp=126, frac=0
    ]

    with open(input_bin_path, 'wb') as bin_file, open(expected_txt_path, 'w') as txt_file:
        for i in range(count):
            if i < len(anchor_specs):
                sign, exp, frac = anchor_specs[i]
            else:
                sign = random.getrandbits(1)
                exp = random.randint(-126, 125)
                frac = random.getrandbits(23)

            biased_exp = exp + 127
            bits = (sign << 31) | (biased_exp << 23) | frac
            denominator = struct.unpack('<f', struct.pack('<I', bits))[0]

            bin_file.write(struct.pack('<ff', 1.0, denominator))

            with localcontext() as ctx:
                ctx.prec = REFERENCE_PRECISION
                result = Decimal.from_float(1.0) / Decimal.from_float(denominator)
                txt_file.write(f"{result}\n")


def validate_cli_arguments(count, input_bin, expected_txt):
    """Validate command-line arguments for the corpus generator."""
    if not (1 <= count <= 65536):
        print("Error: COUNT must be between 1 and 65536", file=sys.stderr)
        sys.exit(1)
    if input_bin == expected_txt:
        print("Error: INPUT_BIN and EXPECTED_TXT must be different paths", file=sys.stderr)
        sys.exit(1)
    try:
        if os.path.exists(input_bin) and os.path.exists(expected_txt):
            if os.path.samefile(input_bin, expected_txt):
                print("Error: INPUT_BIN and EXPECTED_TXT must be different paths", file=sys.stderr)
                sys.exit(1)
    except OSError:
        pass
    if os.path.realpath(input_bin) == os.path.realpath(expected_txt):
        print("Error: INPUT_BIN and EXPECTED_TXT must be different paths", file=sys.stderr)
        sys.exit(1)


def main():
    parser = argparse.ArgumentParser(description='Generate arithmetic input corpus')
    parser.add_argument('mode', choices=['divide', 'pow', 'reciprocal'],
                        help='Arithmetic operation mode: divide, pow, or reciprocal')
    parser.add_argument('count', type=int,
                        help='Number of input entries (1 to 65536)')
    parser.add_argument('input_bin', help='Path to binary input file')
    parser.add_argument('expected_txt', help='Path to expected text output file')
    args = parser.parse_args()

    validate_cli_arguments(args.count, args.input_bin, args.expected_txt)

    if args.mode == 'divide':
        write_division_inputs(args.count, args.input_bin, args.expected_txt)
    elif args.mode == 'pow':
        write_power_inputs(args.count, args.input_bin, args.expected_txt)
    elif args.mode == 'reciprocal':
        write_reciprocal_inputs(args.count, args.input_bin, args.expected_txt)


if __name__ == '__main__':
    main()
