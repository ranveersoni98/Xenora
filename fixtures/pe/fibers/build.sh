#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original Win32 fibers ABI witness with native ARM64 clang and lld.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/fibers_context.exe"}
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    case "$(file -bL "$tool")" in
        *arm64*) ;;
        *) echo "Expected a native ARM64 tool: $tool" >&2; exit 1 ;;
    esac
done
link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-fibers.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ConvertThreadToFiberEx
    ConvertFiberToThread
    CreateFiber
    CreateFiberEx
    DeleteFiber
    SwitchToFiber
    IsThreadAFiber
    FlsAlloc
    FlsGetValue
    FlsSetValue
    GetCurrentThreadStackLimits
    RaiseException
    CreateThread
    WaitForSingleObject
    GetExitCodeThread
    CloseHandle
    GetLastError
    ExitProcess
DEF
cat > vcruntime140.def <<'DEF'
LIBRARY vcruntime140.dll
EXPORTS
    __C_specific_handler
DEF
for module in kernel32 vcruntime140; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/fibers_context.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out" guest.obj kernel32.lib vcruntime140.lib
