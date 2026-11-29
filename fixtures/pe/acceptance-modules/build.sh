#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V2 multi-module package and its negative variants.
# `--check` rebuilds into a scratch directory and compares every image.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-modules.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra \
        -Werror -Wno-microsoft-goto -ffreestanding -fno-builtin -fno-exceptions -fno-rtti \
        -fno-threadsafe-statics -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -mno-stack-arg-probe -I "$here" "$@"
}
link() { arch -arm64 "$linker" /nodefaultlib /timestamp:0 /machine:x64 "$@"; }
# An import library from a module name and the names it exports.
library() {
    name=$1
    shift
    { echo "LIBRARY $name.dll"; echo EXPORTS; for symbol in "$@"; do echo "    $symbol"; done; } \
        > "$name.def"
    arch -arm64 "$linker" /lib /machine:x64 /def:"$name.def" /out:"$name.lib"
}

library kernel32 CloseHandle CreateFileW ExitProcess GetProcessHeap HeapAlloc HeapFree \
    SetFilePointerEx WriteFile
library core XcAlloc XcFree XcLive XcLog
library shapes XsCatalogReady XsMake XsTlsBump XsTlsIndex XsTlsTag
library plugin XpReady XpTlsIndex XpTlsTag XpTotalArea

for unit in core shapes plugin app; do
    compile -c "$here/$unit.cpp" -o "$unit.obj"
done
compile -DFAIL_ATTACH -c "$here/plugin.cpp" -o plugin_fail.obj

dll() { link /dll /entry:DllMain "$@"; }
dll /out:core.dll core.obj kernel32.lib
dll /out:shapes.dll shapes.obj core.lib
dll /out:plugin.dll plugin.obj core.lib shapes.lib
mkdir fail missing cycle
dll /out:fail/plugin.dll plugin_fail.obj core.lib shapes.lib
# A shapes.dll that no longer exports XsMake.
compile -c "$here/shapes_without_make.cpp" -o shapes_without_make.obj
dll /out:missing/shapes.dll shapes_without_make.obj core.lib
link /entry:entry /subsystem:console /out:modules-app.exe app.obj core.lib shapes.lib \
    plugin.lib kernel32.lib

# Two DLLs that import from each other have no initialization order.
library left LeftValue
library right RightValue
compile -DSIDE_LEFT -c "$here/cycle.cpp" -o left.obj
compile -c "$here/cycle.cpp" -o right.obj
dll /out:cycle/left.dll left.obj right.lib
dll /out:cycle/right.dll right.obj left.lib
compile -c "$here/cycle_app.cpp" -o cycle_app.obj
link /entry:entry /subsystem:console /out:cycle/cycle-app.exe cycle_app.obj left.lib kernel32.lib

images="modules-app.exe core.dll shapes.dll plugin.dll fail/plugin.dll missing/shapes.dll \
    cycle/cycle-app.exe cycle/left.dll cycle/right.dll"
for image in $images; do
    if "$check"; then
        cmp "$image" "$here/$image"
    else
        mkdir -p "$here/$(dirname "$image")"
        install -m 0644 "$image" "$here/$image"
    fi
done
