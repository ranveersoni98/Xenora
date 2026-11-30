#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Compile the original Microsoft x64 EH3 scalar package on native Apple Silicon.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang++)}
linker=${LLD_LINK:-}
if [ -z "$linker" ]; then
    linker=/opt/homebrew/opt/lld/bin/lld-link
    if [ ! -x "$linker" ]; then
        linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
    fi
fi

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
        -fexceptions -fcxx-exceptions "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-msvc-eh3.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CreateThread
    WaitForSingleObject
    CloseHandle
    RaiseException
DEF
cat > msvcp140.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0_Lockit@std@@QEAA@H@Z
    ??1_Lockit@std@@QEAA@XZ
DEF
cat > vcruntime140.def <<'DEF'
LIBRARY vcruntime140.dll
EXPORTS
    _CxxThrowException
    __CxxFrameHandler3
DEF
for library in kernel32 msvcp140 vcruntime140; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done

"$clang" --target=x86_64-pc-windows-msvc -c "$here/inert_type_info_vtable.s" -o inert_type_info_vtable.obj
compile -c "$here/provider.cpp" -o provider.obj
compile -c "$here/relay.cpp" -o relay.obj
compile -c "$here/entry.cpp" -o entry.obj
compile -c "$here/control.cpp" -o control.obj

link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/xenora_eh3_provider.dll" /implib:provider.lib provider.obj \
    inert_type_info_vtable.obj msvcp140.lib vcruntime140.lib
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/xenora_eh3_relay.dll" /implib:relay.lib relay.obj provider.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-scalar.exe" entry.obj relay.lib inert_type_info_vtable.obj \
    kernel32.lib msvcp140.lib vcruntime140.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/msvc-eh3-control.exe" control.obj kernel32.lib vcruntime140.lib
