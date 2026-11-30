#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang++)}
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
        -ffreestanding -fno-builtin -fno-rtti -fexceptions -fcxx-exceptions -fthreadsafe-statics -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize "$@"
}

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-msvc-static-initialization.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    AcquireSRWLockExclusive
    ReleaseSRWLockExclusive
    SleepConditionVariableSRW
    WakeConditionVariable
    CreateEventW
    CreateFileW
    WriteFile
    SetEvent
    GetExitCodeThread
    CreateThread
    WaitForSingleObject
    CloseHandle
    ExitProcess
DEF
link /lib "/def:kernel32.def" /machine:x64 "/out:kernel32.lib"
printf 'LIBRARY ucrtbase.dll\nEXPORTS\n atexit\n exit\n' > ucrt.def
printf 'LIBRARY vcruntime140.dll\nEXPORTS\n _CxxThrowException\n __CxxFrameHandler3\n' > vcruntime.def
for lib in ucrt vcruntime; do
    link /lib "/def:$lib.def" /machine:x64 "/out:$lib.lib"
done
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -c "$here/../msvc-eh3-scalar/inert_type_info_vtable.s" -o type-info.obj
compile -c "$here/../msvc-worker-static-tls/directory.cpp" -o directory.obj
for source in provider entry; do
    compile -c "$here/$source.cpp" -o "$source.obj"
done

link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 /base:0x150100000 /include:_tls_used \
    "/out:$out/xenora_static_init.dll" /implib:provider.lib directory.obj provider.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /base:0x150000000 \
    /include:_tls_used "/out:$out/msvc-static-initialization.exe" directory.obj entry.obj type-info.obj provider.lib kernel32.lib ucrt.lib vcruntime.lib
