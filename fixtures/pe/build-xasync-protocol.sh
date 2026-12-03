#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
for tool in "$clang" "$linker"; do
    [ -x "$tool" ] && lipo "$tool" -verify_arch arm64 || { echo "Native ARM64 tool required: $tool" >&2; exit 1; }
done
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-xasync.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY xgameruntime.dll\nEXPORTS\n XTaskQueueCreate\n XTaskQueueDispatch\n XTaskQueueCloseHandle\n XTaskQueueGetCurrentProcessTaskQueue\n XTaskQueueSetCurrentProcessTaskQueue\n XAsyncBegin\n XAsyncSchedule\n XAsyncComplete\n XAsyncGetStatus\n XAsyncGetResult\n XAsyncCancel\n' > xgame.def
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n CreateThread\n' > kernel.def
for lib in xgame kernel; do
    arch -arm64 "$linker" /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done
for mode in normal cancel process wait no-payload result-error; do
    define=
    [ "$mode" = cancel ] && define=-DXENORA_CANCEL
    [ "$mode" = process ] && define=-DXENORA_PROCESS_QUEUE
    [ "$mode" = wait ] && define=-DXENORA_WAIT
    [ "$mode" = no-payload ] && define=-DXENORA_NO_PAYLOAD
    [ "$mode" = result-error ] && define=-DXENORA_RESULT_ERROR
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector -fno-vectorize -fno-slp-vectorize $define -c "$here/xasync-protocol.cpp" -o guest.obj
    arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:guest.exe guest.obj xgame.lib kernel.lib
    destination="$here/xasync-protocol.exe"
    [ "$mode" = normal ] || destination="$here/xasync-protocol-$mode.exe"
    if [ "${1:-}" = --check ]; then cmp guest.exe "$destination"; else install -m 0644 guest.exe "$destination"; fi
done
