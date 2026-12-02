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
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-resident-dependency.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    GetModuleHandleA
    GetModuleHandleExA
    GetProcAddress
    FreeLibrary
    GetEnvironmentVariableA
    SetEnvironmentVariableA
    GetLastError
    ExitProcess
DEF
link /lib "/def:kernel32.def" /machine:x64 "/out:kernel32.lib"
compile -c "$here/provider.cpp" -o provider.obj
compile -DROOT_TAG=10 -c "$here/root.cpp" -o root_a.obj
compile -DROOT_TAG=20 -c "$here/root.cpp" -o root_b.obj
compile -c "$here/entry.cpp" -o entry.obj
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150100000 \
    "/out:$out/xenora_shared_dep.dll" /implib:provider.lib provider.obj
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150200000 \
    "/out:$out/xenora_shared_a.dll" root_a.obj provider.lib kernel32.lib
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150300000 \
    "/out:$out/xenora_shared_b.dll" root_b.obj provider.lib kernel32.lib
cat > forwarder.def <<'DEF'
LIBRARY xenora_shared_forwarder.dll
EXPORTS
    ForwardedValue=xenora_shared_dep.SharedValue
DEF
compile -c "$here/forwarder.cpp" -o forwarder.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 /base:0x150400000 \
    "/out:$out/xenora_shared_forwarder.dll" /implib:forwarder.lib /def:forwarder.def forwarder.obj
compile -c "$here/forwarded_root.cpp" -o forwarded_root.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 /base:0x150500000 \
    "/out:$out/xenora_forwarded_root.dll" forwarded_root.obj forwarder.lib
compile -c "$here/transition_root.cpp" -o transition_root.obj
compile -c "$here/transition_consumer.cpp" -o transition_consumer.obj
link /dll /entry:DllMain /nodefaultlib /timestamp:0 /machine:x64 /base:0x150600000 \
    "/out:$out/xenora_transition_root.dll" /implib:transition_root.lib transition_root.obj kernel32.lib
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 /base:0x150700000 \
    "/out:$out/xenora_transition_consumer.dll" transition_consumer.obj transition_root.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /base:0x150000000 \
    "/out:$out/resident-dependency.exe" entry.obj kernel32.lib
