#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build two hosted Win64 images with native MinGW-w64.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output"
output=$(CDPATH= cd -- "$output" && pwd)
gxx=${MINGW_GXX:-/opt/homebrew/opt/mingw-w64/bin/x86_64-w64-mingw32-g++}
if [ ! -x "$gxx" ] && [ -z "${MINGW_GXX:-}" ]; then
    gxx=$(command -v x86_64-w64-mingw32-g++)
fi

test "$(uname -m)" = arm64
native_check="$here/../../../scripts/check-native-tool.sh"
sh "$native_check" "$gxx"
test "$(arch -arm64 "$gxx" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1plus as ld collect2; do
    tool=$(arch -arm64 "$gxx" "-print-prog-name=$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    sh "$native_check" "$tool"
done
arch -arm64 "$gxx" --version

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-gnu-package-finalizers.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
for optimization in O1 O2; do
    images="$output/$optimization"
    mkdir -p "$images"
    # Both programs are single-threaded. Keep the compiler's hosted PE
    # startup, while excluding the separate thread-safe guard runtime.
    for unit in lifetime consumer; do
        arch -arm64 "$gxx" "-$optimization" -std=c++17 -Wall -Wextra -Werror \
            -fno-exceptions -fno-rtti -fno-threadsafe-statics -c "$here/$unit.cpp" -o "$unit.o"
    done
    arch -arm64 "$gxx" -shared -static-libstdc++ -static-libgcc \
        -Wl,--no-insert-timestamp -Wl,--out-implib,liblifetime.dll.a \
        lifetime.o -o "$images/lifetime.dll"
    arch -arm64 "$gxx" -static-libstdc++ -static-libgcc -Wl,--no-insert-timestamp \
        consumer.o liblifetime.dll.a -o "$images/consumer.exe"
done
