#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$native_check_dir/../../scripts/check-native-tool.sh
if [ ! -f "$native_check" ]; then
    native_check=$native_check_dir/../../../scripts/check-native-tool.sh
fi
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-xtre-startup.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > xgame.def <<'DEF'
LIBRARY xgameruntime.dll
EXPORTS
    XGameRuntimeInitialize
    XGameRuntimeUninitialize
    XTaskQueueCreate
    XTaskQueueDispatch
    XTaskQueueCloseHandle
    XAsyncBegin
    XAsyncSchedule
    XAsyncComplete
    XAsyncGetStatus
    XAsyncGetResult
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
for module in xgame kernel32; do
    arch -arm64 "$linker" /lib /def:"$module.def" /machine:x64 /out:"$module.lib"
done

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 \
    -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti \
    -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/xtre-startup.cpp" -o guest.obj
arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
    /machine:x64 /out:xtre-startup.exe guest.obj xgame.lib kernel32.lib

if "$check"; then
    cmp xtre-startup.exe "$here/xtre-startup.exe"
else
    install -m 0644 xtre-startup.exe "$here/xtre-startup.exe"
fi
