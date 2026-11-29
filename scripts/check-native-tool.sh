#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verify that a host tool contains a native ARM64-family slice. Apple's
# universal clang ships an arm64e slice, not a literal arm64 slice; both are
# native on Apple Silicon and must pass. Intel-only tools must fail.
set -eu

tool=${1:?usage: check-native-tool.sh TOOL}
if [ ! -x "$tool" ]; then
    printf 'Native ARM64 tool required: %s\n' "$tool" >&2
    exit 1
fi

file -L "$tool"
lipo -archs "$tool"

if lipo "$tool" -verify_arch arm64 >/dev/null 2>&1 ||
    lipo "$tool" -verify_arch arm64e >/dev/null 2>&1; then
    otool -L "$tool"
    exit 0
fi

printf 'Native ARM64 tool required: %s\n' "$tool" >&2
exit 1
