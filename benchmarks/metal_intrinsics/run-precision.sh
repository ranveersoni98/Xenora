#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

# Verify arm64
if [ "$(uname -m)" != "arm64" ]; then
    echo "Error: not arm64" >&2
    exit 1
fi

# Accept at most one count arg default 4096
if [ $# -gt 1 ]; then
    echo "Usage: $0 [COUNT]" >&2
    exit 1
fi
COUNT=${1:-4096}

# Resolve script_dir from dirname of $0
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

# repo_root exactly $script_dir/../..
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)

# Create one mktemp -d under $repo_root/artifacts
mkdir -p "$repo_root/artifacts"
output_dir=$(mktemp -d "$repo_root/artifacts/precision_runner_XXXXXX")

# Compile sibling metal-arithmetic-probe.swift
xcrun swiftc -j 2 -O -target arm64-apple-macosx15.0 -module-cache-path "$output_dir" "$script_dir/metal-arithmetic-probe.swift" -o "$output_dir/probe"

# Export MTL layer vars exactly
export MTL_DEBUG_LAYER=1
export MTL_SHADER_VALIDATION=1
export MTL_SHADER_VALIDATION_REPORT_TO_STDERR=1
export MTL_SHADER_VALIDATION_ABORT_ON_FAULT=1

# Two python3 invocations of sibling make_arithmetic_inputs.py MODE COUNT INPUT_BIN EXPECTED_TXT for divide and pow
python3 "$script_dir/make_arithmetic_inputs.py" divide "$COUNT" "$output_dir/divide_inputs.bin" "$output_dir/divide_expected.txt"
python3 "$script_dir/make_arithmetic_inputs.py" pow "$COUNT" "$output_dir/pow_inputs.bin" "$output_dir/pow_expected.txt"

# run_probe shell function args KERNEL MODE
# runs binary SOURCE INPUT_BIN ACTUAL_BIN 1; stdout/stderr per kernel in output dir
# Analyze via sibling measure_ulp.py EXPECTED_TXT ACTUAL_BIN, output per-kernel JSON
run_probe() {
    kernel="$1"
    mode="$2"
    input_bin="$output_dir/${mode}_inputs.bin"
    expected_txt="$output_dir/${mode}_expected.txt"
    actual_bin="$output_dir/${kernel}_actual.bin"

    "$output_dir/probe" "$script_dir/$kernel.metal" "$input_bin" "$actual_bin" 1 \
        >"$output_dir/${kernel}.stdout" \
        2>"$output_dir/${kernel}.stderr"

    python3 "$script_dir/measure_ulp.py" "$expected_txt" "$actual_bin" \
        >"$output_dir/${kernel}.json"
}

# Call for safe-divide and fast-divide with divide, precise-pow and expanded-pow with pow
run_probe "safe-divide" "divide"
run_probe "fast-divide" "divide"
run_probe "precise-pow" "pow"
run_probe "expanded-pow" "pow"

# Print the output path
echo "$output_dir"
