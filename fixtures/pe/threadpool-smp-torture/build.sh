#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original SMP threadpool drain witness.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/threadpool_smp_torture.exe"}
case "$out" in
    /*) ;;
    *) out="$PWD/$out" ;;
esac
if [ "${1:-}" = "--check" ]; then
    out="$here/threadpool_smp_torture.exe"
fi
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
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-apcol.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    GetActiveProcessorCount
    GetCurrentProcessorNumber
    SetThreadAffinityMask
    CreateThreadpoolWork
    SubmitThreadpoolWork
    WaitForThreadpoolWorkCallbacks
    CloseThreadpoolWork
    CreateThreadpoolTimer
    SetThreadpoolTimerEx
    WaitForThreadpoolTimerCallbacks
    CloseThreadpoolTimer
    CreateThread
    ResumeThread
    CreateEventA
    SetEvent
    WaitForSingleObject
    GetExitCodeThread
    CloseHandle
    ExitProcess
DEF
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/threadpool_smp_torture.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out.new" guest.obj kernel32.lib
if [ "${1:-}" = "--check" ]; then
    cmp "$out.new" "$out"
    rm "$out.new"
else
    mv "$out.new" "$out"
fi
