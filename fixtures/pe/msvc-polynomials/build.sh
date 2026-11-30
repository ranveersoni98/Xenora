#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo -verify_arch arm64 "$tool"
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-polynomials.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140_2.dll
EXPORTS
    __std_smf_hermite
    __std_smf_hermitef
    __std_smf_laguerre
    __std_smf_laguerref
    __std_smf_assoc_laguerre
    __std_smf_assoc_laguerref
    __std_smf_legendre
    __std_smf_legendref
    __std_smf_assoc_legendre
    __std_smf_assoc_legendref
DEF
cat > kernel.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    LoadLibraryA
    GetModuleHandleA
    GetProcAddress
    GetLastError
    FreeLibrary
DEF
for lib in msvcp kernel; do
    link /lib "/def:$lib.def" /machine:x64 "/out:$lib.lib"
done

compile() {
    source=$1
    object=$2
    shift 2
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 \
        -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti \
        -fno-stack-protector "$@" -c "$here/$source" -o "$object"
}

build() {
    name=$1
    shift
    compile guest.cpp "$name.obj" "$@"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/$name.exe" "$name.obj" msvcp.lib kernel.lib
}

build msvc-polynomials
build msvc-polynomials-refused -DREFUSE_DEGREE
build msvc-polynomials-refused-order -DREFUSE_ORDER
build msvc-polynomials-refused-domain -DREFUSE_DOMAIN
build msvc-polynomials-refused-infinity -DREFUSE_INFINITY

compile guest.cpp provider.obj -DPOLYNOMIALS_DLL
link /dll /entry:module_entry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-polynomial-provider.dll" /implib:provider.lib provider.obj msvcp.lib
compile load.cpp load.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-polynomials-load.exe" load.obj kernel.lib
