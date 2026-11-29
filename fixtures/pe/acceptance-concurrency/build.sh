#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V3 concurrency guest and its deadlock variant.
# `--check` rebuilds into a scratch directory and compares both images.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-concurrency.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
        -Wno-unused-function -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize \
        -fno-slp-vectorize -mno-stack-arg-probe "$@"
}
compile -c "$here/concurrent.c" -o concurrent.obj
compile -DDEADLOCK -c "$here/concurrent.c" -o deadlock.obj

# One import library per module, from the declarations in guest.h. Names are
# routed by their documented home module.
names=$(sed -n 's/^IMPORT .*[ *]\([A-Za-z][A-Za-z0-9]*\)(.*/\1/p' "$here/guest.h")
{ echo "LIBRARY kernel32.dll"; echo EXPORTS
  echo "$names" | grep -v -e '^X' -e '^WaitOnAddress$' -e '^WakeByAddress' | sed 's/^/    /'; } > kernel32.def
{ echo "LIBRARY api-ms-win-core-synch-l1-2-0.dll"; echo EXPORTS
  echo "$names" | grep -e '^WaitOnAddress$' -e '^WakeByAddress' | sed 's/^/    /'; } > synch.def
{ echo "LIBRARY xgameruntime.dll"; echo EXPORTS
  echo "$names" | grep '^X' | sed 's/^/    /'; } > xgame.def
for module in kernel32 synch xgame; do
    arch -arm64 "$linker" /lib /machine:x64 /def:"$module.def" /out:"$module.lib"
done

for program in concurrent deadlock; do
    arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 \
        /machine:x64 /out:"$program.exe" "$program.obj" kernel32.lib synch.lib xgame.lib
    if "$check"; then
        cmp "$program.exe" "$here/$program.exe"
    else
        install -m 0644 "$program.exe" "$here/$program.exe"
    fi
done
