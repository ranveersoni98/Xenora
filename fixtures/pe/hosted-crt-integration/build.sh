#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../../.." && pwd)
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)

gcc=${MINGW_GCC:-/opt/homebrew/opt/mingw-w64/bin/x86_64-w64-mingw32-gcc}
if [ ! -x "$gcc" ] && [ -z "${MINGW_GCC:-}" ]; then
    gcc=$(command -v x86_64-w64-mingw32-gcc)
fi

test "$(uname -m)" = arm64
sh "$root/scripts/check-native-tool.sh" "$gcc"
test "$(arch -arm64 "$gcc" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1 as ld collect2; do
    tool=$(arch -arm64 "$gcc" -print-prog-name="$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    sh "$root/scripts/check-native-tool.sh" "$tool"
done

for optimization in O1 O2; do
    arch -arm64 "$gcc" "-$optimization" -mcrtdll=ucrtbase -std=c17 \
        -Wall -Wextra -Werror -fno-builtin -Wl,--no-insert-timestamp \
        -o "$output/r1-hosted-crt-$optimization.exe" "$here/guest.c"
done
