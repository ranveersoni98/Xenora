#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

if [ "$(uname -m)" != "arm64" ]; then
    echo "Error: not arm64" >&2
    exit 1
fi

if [ $# -gt 1 ]; then
    echo "Usage: $0 [COUNT]" >&2
    exit 1
fi
COUNT=${1:-4096}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
. "$repo_root/scripts/lib/timeout.sh"
python_bin=${PYTHON_BIN:-python3}

mkdir -p "$repo_root/artifacts"
output_dir=$(mktemp -d "$repo_root/artifacts/precision_runner_XXXXXX")

record_arm64() {
    executable=$1
    file "$executable"
    architectures=$(lipo -archs "$executable")
    printf '%s\n' "$architectures"
    otool -L "$executable"
    case "$architectures" in
        *arm64*) ;;
        *) echo "Error: $executable has no ARM64 architecture" >&2; exit 1 ;;
    esac
}

record_arm64 "$(command -v "$python_bin")" >"$output_dir/python-architecture.txt"
record_arm64 "$(xcrun --find swiftc)" >"$output_dir/swiftc-architecture.txt"
"$python_bin" --version >"$output_dir/python-version.txt" 2>&1
xcrun swiftc --version >"$output_dir/swiftc-version.txt" 2>&1

"$python_bin" "$script_dir/make_arithmetic_inputs.py" divide "$COUNT" "$output_dir/divide_inputs.bin" "$output_dir/divide_expected.txt"
"$python_bin" "$script_dir/make_arithmetic_inputs.py" pow "$COUNT" "$output_dir/pow_inputs.bin" "$output_dir/pow_expected.txt"
"$python_bin" "$script_dir/make_arithmetic_inputs.py" reciprocal "$COUNT" "$output_dir/reciprocal_inputs.bin" "$output_dir/reciprocal_expected.txt"

xcrun swiftc -j 2 -O -target arm64-apple-macosx15.0 -module-cache-path "$output_dir" "$script_dir/metal-arithmetic-probe.swift" -o "$output_dir/probe"
record_arm64 "$output_dir/probe" >"$output_dir/probe-architecture.txt"
if [ "$(lipo -archs "$output_dir/probe")" != arm64 ]; then
    echo "Error: precision probe is not an ARM64 executable" >&2
    exit 1
fi

export MTL_DEBUG_LAYER=1
export MTL_SHADER_VALIDATION=1
export MTL_SHADER_VALIDATION_REPORT_TO_STDERR=1
export MTL_SHADER_VALIDATION_ABORT_ON_FAULT=1

run_probe() {
    kernel="$1"
    mode="$2"
    result_name="${3:-$kernel}"
    input_bin="$output_dir/${mode}_inputs.bin"
    expected_txt="$output_dir/${mode}_expected.txt"
    actual_bin="$output_dir/${result_name}_actual.bin"

    timeout 30s "$output_dir/probe" "$script_dir/$kernel.metal" "$input_bin" "$actual_bin" 1 \
        >"$output_dir/${result_name}.stdout" \
        2>"$output_dir/${result_name}.stderr"

    "$python_bin" "$script_dir/measure_ulp.py" "$expected_txt" "$actual_bin" \
        >"$output_dir/${result_name}.json"
}

run_probe "safe-divide" "divide"
run_probe "fast-divide" "divide"
run_probe "precise-pow" "pow"
run_probe "expanded-pow" "pow"
run_probe "safe-divide" "reciprocal" "safe-divide-reciprocal"
run_probe "fast-divide" "reciprocal" "fast-divide-reciprocal"

echo "$output_dir"
