#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original Microsoft x64 EH3 scalar rethrow witness on native Apple Silicon.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang++)}
linker=$(sh "$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/../../../scripts/find-win64-linker.sh")

test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
compile() {
    "$clang" --target=x86_64-pc-windows-msvc -std=c++20 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-rtti \
        -fexceptions -fcxx-exceptions -c "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-eh3-rethrow.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
cat > vcruntime140.def <<'DEF'
LIBRARY vcruntime140.dll
EXPORTS
    _CxxThrowException
    __CxxFrameHandler3
DEF
for library in kernel32 vcruntime140; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done

"$clang" --target=x86_64-pc-windows-msvc -c "$here/../msvc-eh3-scalar/inert_type_info_vtable.s" -o type-info.obj
compile "$here/witness.cpp" -o rethrow.obj
compile -DRETHROW_HELPER "$here/witness.cpp" -o helper.obj
compile "$here/noactive.cpp" -o noactive.obj
compile "$here/fresh_nested.cpp" -o nested.obj
compile -DFRESH_NESTED_CONTROL "$here/fresh_nested.cpp" -o nested-control.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-rethrow.exe" rethrow.obj type-info.obj kernel32.lib vcruntime140.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-rethrow-helper.exe" helper.obj type-info.obj kernel32.lib vcruntime140.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-noactive.exe" noactive.obj kernel32.lib vcruntime140.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-fresh-nested.exe" nested.obj type-info.obj kernel32.lib vcruntime140.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-fresh-nested-control.exe" nested-control.obj type-info.obj kernel32.lib vcruntime140.lib
