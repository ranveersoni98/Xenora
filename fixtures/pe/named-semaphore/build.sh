#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original named semaphore fixture with native clang/LLD. No Windows SDK is
# needed: the import libraries come from the documented export names alone.
set -eu

usage() {
    echo "usage: $0 [--check]" >&2
    exit 2
}

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || usage; check=true ;;
    *) usage ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$native_check_dir/../../scripts/check-native-tool.sh
if [ ! -f "$native_check" ]; then
    native_check=$native_check_dir/../../../scripts/check-native-tool.sh
fi
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-named-semaphore.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateSemaphoreA
    CreateSemaphoreExW
    DuplicateHandle
    ExitProcess
    GetLastError
    OpenSemaphoreA
    OpenSemaphoreW
    ReleaseSemaphore
    WaitForSingleObject
DEF
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
cat > synch.def <<'DEF'
LIBRARY api-ms-win-core-synch-l1-2-1.dll
EXPORTS
    CreateSemaphoreW
DEF
link /lib /def:synch.def /machine:x64 /out:synch.lib

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/entry.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:named-semaphore.exe guest.obj kernel32.lib synch.lib

if "$check"; then
    cmp named-semaphore.exe "$here/named-semaphore.exe"
else
    install -m 0644 named-semaphore.exe "$here/named-semaphore.exe"
fi
