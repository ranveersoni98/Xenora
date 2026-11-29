#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

gxx=${MINGW_GXX:-/opt/homebrew/opt/mingw-w64/bin/x86_64-w64-mingw32-g++}
if [ ! -x "$gxx" ] && [ -z "${MINGW_GXX:-}" ]; then
    gxx=$(command -v x86_64-w64-mingw32-g++)
fi
native_tool() {
    file -L "$1"
    lipo -archs "$1"
    lipo "$1" -verify_arch arm64
    otool -L "$1"
}
test "$(uname -m)" = arm64
native_tool "$gxx"
arch -arm64 "$gxx" --version
test "$(arch -arm64 "$gxx" -dumpmachine)" = x86_64-w64-mingw32
for helper in cc1plus as ld collect2 nm; do
    tool=$(arch -arm64 "$gxx" "-print-prog-name=$helper")
    if [ ! -x "$tool" ]; then
        tool=$(command -v "$tool")
    fi
    native_tool "$tool"
done
nm=$tool

unwinder=libgcc_s_seh-1.dll
runtime=$(arch -arm64 "$gxx" "-print-file-name=$unwinder")
test "$runtime" != "$unwinder"
test -f "$runtime"
runtime_dir=$(CDPATH= cd -- "$(dirname -- "$runtime")" && pwd -P)
printf '%s\n' "$runtime_dir/$(basename -- "$runtime")" > "$out/unwinder-path.txt"

for opt in O1 O2; do
    for provider in pthread standard; do
        case "$provider" in
            pthread) direct=1 ;;
            standard) direct=0 ;;
        esac
        for scenario in control contended; do
            case "$scenario" in
                control) contended=0 ;;
                contended) contended=1 ;;
            esac
            image="$out/$provider-$scenario-$opt"
            arch -arm64 "$gxx" "-$opt" -DDIRECT_PTHREAD="$direct" -DCONTENDED="$contended" \
                -std=c++17 -Wall -Wextra -Werror -static-libstdc++ -shared-libgcc \
                "$here/guest.cpp" -o "$image.exe"
            arch -arm64 "$nm" "$image.exe" > "$image.symbols"
        done
    done
done
