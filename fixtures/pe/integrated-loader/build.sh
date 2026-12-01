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
        -ffreestanding -fno-builtin -fno-rtti -fno-exceptions -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize "$@"
}
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-integrated-loader.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CreateThread
    ResumeThread
    WaitForSingleObject
    CloseHandle
    LoadLibraryExA
    LoadLibraryExW
    GetModuleHandleA
    GetProcAddress
    FreeLibrary
    ExitProcess
    GetEnvironmentVariableA
    SetEnvironmentVariableA
    GetLastError
    GetCurrentThreadId
DEF
link /lib "/def:kernel32.def" /machine:x64 "/out:kernel32.lib"
compile -c "$here/provider.cpp" -o provider.obj
compile -c "$here/root.cpp" -o root.obj
compile -c "$here/directory.cpp" -o directory.obj
compile -c "$here/entry.cpp" -o entry.obj
compile -c "$here/delay.cpp" -o delay.obj
link /dll /entry:ProviderMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150200000 \
    "/def:$here/provider.def" "/out:$out/xenora_integrated_provider.dll" /implib:provider.lib provider.obj kernel32.lib
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150100000 /include:_tls_used \
    /delayload:xenora_integrated_provider.dll "/out:$out/xenora_integrated_root.dll" \
    directory.obj root.obj delay.obj provider.lib kernel32.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /base:0x150000000 \
    "/out:$out/integrated-loader.exe" entry.obj kernel32.lib
