#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
gcc=${MINGW_GCC:-$(command -v x86_64-w64-mingw32-gcc)}
native_check="$here/../../../scripts/check-native-tool.sh"

test "$(uname -m)" = arm64
sh "$native_check" "$gcc"
test "$(arch -arm64 "$gcc" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1 as ld collect2; do
    tool=$(arch -arm64 "$gcc" "-print-prog-name=$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    sh "$native_check" "$tool"
done

for optimization in O1 O2; do
    arch -arm64 "$gcc" "-$optimization" -std=c11 -Wall -Wextra -Werror \
        -fno-builtin -Wl,--no-insert-timestamp "$here/entry.c" \
        -o "$output/environment-ansi-limit-$optimization.exe"
done
