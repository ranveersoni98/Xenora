#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original hosted spawn environment guest as x86-64 PE.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?usage: build-guest-spawn-environment.sh OUTPUT_DIRECTORY}
gcc=${MINGW_GCC:-/opt/homebrew/opt/mingw-w64/bin/x86_64-w64-mingw32-gcc}
if [ ! -x "$gcc" ] && [ -z "${MINGW_GCC:-}" ]; then
    gcc=$(command -v x86_64-w64-mingw32-gcc)
fi

test "$(uname -m)" = arm64
native_check="$here/../../scripts/check-native-tool.sh"
sh "$native_check" "$gcc"
test "$(arch -arm64 "$gcc" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1 as ld collect2; do
    tool=$(arch -arm64 "$gcc" "-print-prog-name=$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    sh "$native_check" "$tool"
done
arch -arm64 "$gcc" --version

mkdir -p "$output"
for optimization in O1 O2; do
    arch -arm64 "$gcc" "-$optimization" -Wall -Wextra -Werror -fno-builtin \
        -Wl,--no-insert-timestamp "$here/guest_spawn_environment.c" \
        -o "$output/spawn-environment-$optimization.exe"
done
