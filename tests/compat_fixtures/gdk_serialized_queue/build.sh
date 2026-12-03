#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd)
source_dir="$root/tests/compat_fixtures/gdk_serialized_queue"
out=${1:-"$root/artifacts/gdk-serialized-queue"}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
[ "$(uname -m)" = arm64 ] || { echo 'Native ARM64 host required' >&2; exit 1; }
clang=$(xcrun --find clang)
linker=$(sh "$root/scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done > "$out/toolchain-native.txt"
"$linker" /lib /machine:x64 "/def:$source_dir/xgameruntime.def" "/out:$out/xgameruntime.lib"
"$linker" /lib /machine:x64 "/def:$source_dir/kernel32.def" "/out:$out/kernel32.lib"
"$clang" -target x86_64-pc-windows-msvc -ffreestanding -O0 -c "$source_dir/queue.c" -o "$out/queue.obj"
"$linker" /timestamp:0 /machine:x64 /entry:launch_entry /subsystem:console /nodefaultlib "/out:$out/queue.exe" "$out/queue.obj" "$out/xgameruntime.lib" "$out/kernel32.lib"
