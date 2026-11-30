#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Resolve a native ARM64 lld-link for cross-compiling Win64 PE images.
#
# Usage:  linker=$(sh scripts/find-win64-linker.sh)
#
# Returns the path to the first usable native ARM64 linker found, trying:
#   1. $LLD_LINK environment override
#   2. Homebrew LLVM formula: /opt/homebrew/opt/lld/bin/lld-link
#   3. Homebrew LLVM formula (fallback): /opt/homebrew/opt/llvm/bin/lld-link
#   4. PATH lookup: command -v lld-link
#   5. Homebrew bin symlink: /opt/homebrew/bin/lld-link
#   6. Rust sysroot rust-lld (older Rust distributions)
#
# Exits non-zero with a diagnostic if no usable linker is found.
set -eu

check_arm64() {
    tool=$1
    [ -x "$tool" ] || return 1
    lipo "$tool" -verify_arch arm64 >/dev/null 2>&1 ||
        lipo "$tool" -verify_arch arm64e >/dev/null 2>&1 || return 1
    return 0
}

# 1. Explicit override
if [ -n "${LLD_LINK:-}" ]; then
    if check_arm64 "$LLD_LINK"; then
        printf '%s\n' "$LLD_LINK"
        exit 0
    fi
    printf 'LLD_LINK=%s is not a usable native ARM64 linker\n' "$LLD_LINK" >&2
    exit 1
fi

# 2–6. Search cascade
for candidate in \
    /opt/homebrew/opt/lld/bin/lld-link \
    /opt/homebrew/opt/llvm/bin/lld-link \
    "$(command -v lld-link 2>/dev/null || true)" \
    /opt/homebrew/bin/lld-link \
    "$(rustc --print sysroot 2>/dev/null || true)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
do
    [ -n "$candidate" ] || continue
    if check_arm64 "$candidate"; then
        printf '%s\n' "$candidate"
        exit 0
    fi
done

printf 'No native ARM64 lld-link found. Install LLVM: brew install lld\n' >&2
exit 1
