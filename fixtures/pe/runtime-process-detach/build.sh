#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang++}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done
compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c++17 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-rtti -fno-exceptions -funwind-tables -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize "$@"
}
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-runtime-process-detach.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    GetModuleHandleA
    GetModuleHandleExA
    GetProcAddress
    GetExitCodeThread
    RaiseException
    GetEnvironmentVariableA
    SetEnvironmentVariableA
    ExitProcess
    TerminateProcess
    CreateThread
    WaitForSingleObject
DEF
link /lib "/def:kernel32.def" /machine:x64 "/out:kernel32.lib"
compile -c "$here/provider.cpp" -o provider.obj
compile -DROOT_TAG=65 -c "$here/root.cpp" -o a.obj
compile -DROOT_TAG=66 -c "$here/root.cpp" -o b.obj
compile -c "$here/entry.cpp" -o entry.obj
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150100000 /include:_tls_used \
    "/out:$out/xenora_shutdown_provider.dll" /implib:provider.lib provider.obj kernel32.lib
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150200000 \
    "/out:$out/xenora_shutdown_a.dll" a.obj provider.lib kernel32.lib
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150300000 \
    "/out:$out/xenora_shutdown_b.dll" b.obj provider.lib kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /base:0x150000000 \
    "/out:$out/runtime-process-detach.exe" entry.obj kernel32.lib
