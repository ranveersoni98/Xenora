#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build original freestanding Win64 PE storage and timer acceptance witnesses.
# Requires native ARM64 clang, linker and llvm-readobj. No Windows SDK or CRT.
# Usage: sh build.sh OUTPUT_DIRECTORY
# CLANG and LLVM_READOBJ may override the native tools.
# The four storage variants and three timer variants are separate executables so
# an unresolved timer import or a failed large-file check cannot hide another
# requirement. Run each through the normal Xenora PE startup path. Success is
# guest exit status zero; a nonzero status is a diagnostic or runtime refusal.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
readobj=${LLVM_READOBJ:-}
if [ -z "$readobj" ]; then
    readobj=$(command -v llvm-readobj 2>/dev/null || true)
fi
if [ -z "$readobj" ]; then
    readobj=/opt/homebrew/opt/llvm/bin/llvm-readobj
fi

test "$(uname -m)" = arm64
for tool in "$clang" "$linker" "$readobj"; do
    test -x "$tool"
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64 || lipo "$tool" -verify_arch arm64e
    otool -L "$tool"
done
"$clang" --version > "$out/compiler.txt"

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-storage-timers.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CreateFileW
    ReadFile
    WriteFile
    SetFilePointerEx
    GetFileSizeEx
    CloseHandle
    GetLastError
    CreateDirectoryW
    FindFirstFileW
    FindNextFileW
    FindClose
    GetDiskFreeSpaceW
    QueryPerformanceCounter
    QueryPerformanceFrequency
    InitializeSRWLock
    InitializeConditionVariable
    AcquireSRWLockExclusive
    ReleaseSRWLockExclusive
    SleepConditionVariableSRW
    CreateWaitableTimerW
    SetWaitableTimer
    WaitForSingleObject
    Sleep
DEF
cat > winmm.def <<'DEF'
LIBRARY winmm.dll
EXPORTS
    timeGetTime
DEF
for library in kernel32 winmm; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done

build() {
    source=$1
    variant=$2
    name=$3
    shift 3
    "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -DCASE="$variant" \
        -c "$here/$source.c" -o "$out/$name.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/$name.exe" "$out/$name.obj" kernel32.lib winmm.lib
    "$readobj" --file-headers --coff-imports "$out/$name.exe" > "$out/$name-pe.txt"
    grep -Fq 'IMAGE_FILE_MACHINE_AMD64' "$out/$name-pe.txt"
    grep -Fq 'Magic: 0x20B' "$out/$name-pe.txt"
    grep -Fq 'Symbol: ExitProcess ' "$out/$name-pe.txt"
    for symbol in "$@"; do
        grep -Fq "Symbol: $symbol " "$out/$name-pe.txt"
    done
    file "$out/$name.exe"
}

build storage 0 storage-control CreateFileW ReadFile WriteFile SetFilePointerEx GetFileSizeEx CloseHandle
build storage 1 storage-large CreateFileW ReadFile WriteFile SetFilePointerEx GetFileSizeEx CloseHandle
build storage 2 storage-aligned CreateFileW ReadFile WriteFile SetFilePointerEx GetDiskFreeSpaceW GetLastError CloseHandle
build storage 3 storage-enum CreateFileW WriteFile CloseHandle GetLastError CreateDirectoryW FindFirstFileW FindNextFileW FindClose
build timers 0 timers-control QueryPerformanceCounter QueryPerformanceFrequency InitializeSRWLock InitializeConditionVariable AcquireSRWLockExclusive ReleaseSRWLockExclusive SleepConditionVariableSRW GetLastError
build timers 1 timers-waitable QueryPerformanceCounter QueryPerformanceFrequency CreateWaitableTimerW SetWaitableTimer WaitForSingleObject CloseHandle
build timers 2 timers-mm-clock QueryPerformanceCounter QueryPerformanceFrequency Sleep timeGetTime
grep -Fq 'Name: winmm.dll' "$out/timers-mm-clock-pe.txt"
printf '%s\n' "Storage/timer PE witnesses and import reports written to $out"
