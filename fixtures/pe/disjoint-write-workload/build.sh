#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Compile an original x86-64 PE using only ARM64 host tools.
set -eu

if [ "$#" -gt 1 ]; then
    echo "usage: $0 [OUTPUT_DIRECTORY]" >&2
    exit 2
fi
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$here/../../..
out=${1:-"$root/artifacts/disjoint-write-workload"}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$root/scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    sh "$root/scripts/check-native-tool.sh" "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-disjoint-write-workload.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CreateThread
    CreateEventW
    SetEvent
    WaitForSingleObject
    GetExitCodeThread
    GetCurrentThreadId
    CloseHandle
    ExitProcess
DEF
cat > workload.def <<'DEF'
LIBRARY xenora_multicore_workload.dll
EXPORTS
    XenoraWorkloadWorkers
    XenoraWorkloadWorker
    XenoraWorkloadTotal
DEF
link /lib /machine:x64 /def:kernel32.def /out:kernel32.lib
link /lib /machine:x64 /def:workload.def /out:workload.lib
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c++17 -O1 \
    -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti \
    -fno-stack-protector -fno-vectorize -fno-slp-vectorize -mno-stack-arg-probe \
    -c "$here/workload.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/disjoint-write-workload.exe" guest.obj kernel32.lib workload.lib
file "$out/disjoint-write-workload.exe"
