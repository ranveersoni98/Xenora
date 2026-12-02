#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")

test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-msvc-class-throw.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel32.def
printf 'LIBRARY vcruntime140.dll\nEXPORTS\n __CxxFrameHandler3\n' > vcruntime140.def
cat > msvcp140.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
 ?_Throw_C_error@std@@YAXH@Z
 ?_Xout_of_range@std@@YAXPEBD@Z
 ?_Xbad_alloc@std@@YAXXZ
DEF
for library in kernel32 vcruntime140 msvcp140; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -c \
    "$here/inert_type_info_vtable.s" -o inert_type_info_vtable.obj
for case_number in 1 2 3; do
    image="msvc-class-throw-case$case_number"
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c++17 \
        -O2 "-DCASE=$case_number" -fexceptions -frtti \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -Wall -Wextra -Werror -c "$here/class_throw.cpp" -o "$image.obj"
    link /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
        "/out:$out/$image.exe" "$image.obj" inert_type_info_vtable.obj \
        kernel32.lib vcruntime140.lib msvcp140.lib
done
